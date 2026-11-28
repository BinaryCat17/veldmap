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
        for tri in cluster.fill_indices.chunks_exact(3) {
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
}

#[test]
fn frame_pixel_affine_composition_and_polygon_area_hole_subtraction() {
    use crate::geo::{
        Datum, Frame, HelmertConvention, KRASOVSKY, Projection, System, polygon_area_m2,
    };

    // Identical Pulkovo 1942 datum in CoordinateFrame vs PositionVector must compare equal in `same_crs`.
    let d_cf = Datum {
        ellipsoid: KRASOVSKY,
        shift_m: [23.57, -140.95, -79.8],
        rotate_sec: [0.0, -0.35, -0.79],
        scale_ppm: -0.22,
        convention: HelmertConvention::CoordinateFrame,
    };
    let d_pv = Datum::from_towgs84(KRASOVSKY, d_cf.to_towgs84());
    let p_a = Projection::transverse_named(
        System {
            datum: d_cf,
            central_meridian_deg: 39.0,
            origin_lat_deg: 0.0,
            scale: 1.0,
            false_easting_m: 500_000.0,
            false_northing_m: 0.0,
            unit_to_metres: 1.0,
        },
        "Label A",
    );
    let p_b = Projection::transverse_named(
        System {
            datum: d_pv,
            central_meridian_deg: 39.0,
            origin_lat_deg: 0.0,
            scale: 1.0,
            false_easting_m: 500_000.0,
            false_northing_m: 0.0,
            unit_to_metres: 1.0,
        },
        "Label B",
    );
    assert!(p_a.same_crs(&p_b));

    // Mixed-GSD 10 m -> 20 m UTM frames share CRS: pixel (10.5, 20.5) on 10 m -> (5.25, 10.25) on 20 m.
    let utm = Projection::from_epsg(32637).expect("UTM 37N");
    let f10 = Frame::from_pixel_affine(
        utm.clone(),
        [10.0, 0.0, 500_000.0, 0.0, -10.0, 5_250_000.0],
        100,
        100,
    )
    .expect("10 m frame");
    let f20 =
        Frame::from_pixel_affine(utm, [20.0, 0.0, 500_000.0, 0.0, -20.0, 5_250_000.0], 50, 50)
            .expect("20 m frame");
    let m = f10
        .pixel_affine_to(100, 100, &f20, 50, 50)
        .expect("shared CRS affine");
    let tx = m[0] * 10.5 + m[1] * 20.5 + m[2];
    let ty = m[3] * 10.5 + m[4] * 20.5 + m[5];
    assert!((tx - 5.25).abs() < 1e-12);
    assert!((ty - 10.25).abs() < 1e-12);

    // Unclamped fraction succeeds outside [0, 1]^2.
    let (lat_out, lon_out) = f10.geodetic(-0.5, 1.5);
    let (fx_out, fy_out) = f10
        .fraction_at_unclamped(lat_out, lon_out)
        .expect("unclamped inverse");
    assert!((fx_out - (-0.5)).abs() < 1e-6);
    assert!((fy_out - 1.5).abs() < 1e-6);

    // Hole subtraction in polygon_area_m2.
    let poly_no_hole = Polygon {
        exterior: Ring {
            points: vec![
                GeoPoint::new(0.0, 0.0),
                GeoPoint::new(0.0, 1.0),
                GeoPoint::new(1.0, 1.0),
                GeoPoint::new(1.0, 0.0),
            ],
        },
        holes: Vec::new(),
    };
    let poly_with_hole = Polygon {
        exterior: poly_no_hole.exterior.clone(),
        holes: vec![Ring {
            points: vec![
                GeoPoint::new(0.25, 0.25),
                GeoPoint::new(0.25, 0.75),
                GeoPoint::new(0.75, 0.75),
                GeoPoint::new(0.75, 0.25),
            ],
        }],
    };
    let full = polygon_area_m2(&poly_no_hole);
    let net = polygon_area_m2(&poly_with_hole);
    assert!((net - full * 0.75).abs() / full < 1e-3);
}
