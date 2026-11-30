use super::*;
use crate::geo::ground_m;

#[test]
fn wkb_round_trips_all_six_geometry_types() {
    let cases = vec![
        GeoJsonGeometry::Point(GeoPoint::new(47.2357, 39.7015)),
        GeoJsonGeometry::MultiPoint(vec![
            GeoPoint::new(10.0, 20.0),
            GeoPoint::new(-33.8688, 151.2093),
        ]),
        GeoJsonGeometry::LineString(vec![
            GeoPoint::new(47.0, 39.0),
            GeoPoint::new(47.1, 39.2),
            GeoPoint::new(47.2, 39.1),
        ]),
        GeoJsonGeometry::MultiLineString(vec![
            vec![GeoPoint::new(0.0, 0.0), GeoPoint::new(1.0, 1.0)],
            vec![GeoPoint::new(2.0, 3.0), GeoPoint::new(4.0, 5.0)],
        ]),
        GeoJsonGeometry::Polygon(Polygon::with_holes(
            Ring {
                points: vec![
                    GeoPoint::new(47.0, 39.0),
                    GeoPoint::new(47.0, 39.4),
                    GeoPoint::new(47.4, 39.4),
                    GeoPoint::new(47.4, 39.0),
                ],
            },
            vec![Ring {
                points: vec![
                    GeoPoint::new(47.1, 39.1),
                    GeoPoint::new(47.3, 39.1),
                    GeoPoint::new(47.3, 39.3),
                    GeoPoint::new(47.1, 39.3),
                ],
            }],
        )),
        GeoJsonGeometry::MultiPolygon(vec![
            Polygon::new(Ring {
                points: vec![
                    GeoPoint::new(0.0, 0.0),
                    GeoPoint::new(0.0, 1.0),
                    GeoPoint::new(1.0, 1.0),
                ],
            }),
            Polygon::new(Ring {
                points: vec![
                    GeoPoint::new(2.0, 2.0),
                    GeoPoint::new(2.0, 3.0),
                    GeoPoint::new(3.0, 3.0),
                ],
            }),
        ]),
    ];

    for geom in cases {
        let wkb = encode_wkb(&geom).expect("encode WKB");
        let decoded = decode_wkb(&wkb)
            .expect("decode WKB")
            .expect("non-empty geometry");
        assert_eq!(decoded, geom);
        let bbox = wkb_raw_bbox(&wkb)
            .expect("wkb_raw_bbox")
            .expect("non-empty bbox");
        let expected = geom.bbox().expect("geom bbox");
        for i in 0..4 {
            assert!((bbox[i] - expected[i]).abs() < 1e-12);
        }
    }
}

#[test]
fn wkb_decodes_big_endian_iso_z_zm_ewkb_srid_and_empty_geometries() {
    // Big-endian ISO PointZM (type 3001).
    let mut be_point_zm = Vec::new();
    be_point_zm.push(0u8); // XDR big-endian
    be_point_zm.extend_from_slice(&3001u32.to_be_bytes());
    be_point_zm.extend_from_slice(&39.5f64.to_be_bytes()); // x = lon
    be_point_zm.extend_from_slice(&47.25f64.to_be_bytes()); // y = lat
    be_point_zm.extend_from_slice(&125.0f64.to_be_bytes()); // z
    be_point_zm.extend_from_slice(&999.0f64.to_be_bytes()); // m
    assert_eq!(
        decode_wkb(&be_point_zm).expect("PointZM"),
        Some(GeoJsonGeometry::Point(GeoPoint::new(47.25, 39.5)))
    );

    // Little-endian EWKB PointZ with SRID=4326.
    let mut ewkb_pt = Vec::new();
    ewkb_pt.push(1u8); // NDR little-endian
    let ewkb_type = WKB_POINT | EWKB_Z_FLAG | EWKB_SRID_FLAG;
    ewkb_pt.extend_from_slice(&ewkb_type.to_le_bytes());
    ewkb_pt.extend_from_slice(&4326u32.to_le_bytes());
    ewkb_pt.extend_from_slice(&13.405f64.to_le_bytes());
    ewkb_pt.extend_from_slice(&52.52f64.to_le_bytes());
    ewkb_pt.extend_from_slice(&34.0f64.to_le_bytes());
    assert_eq!(
        decode_wkb(&ewkb_pt).expect("EWKB PointZ"),
        Some(GeoJsonGeometry::Point(GeoPoint::new(52.52, 13.405)))
    );

    // POINT EMPTY encoded as (NaN, NaN).
    let mut empty_pt = vec![1u8];
    empty_pt.extend_from_slice(&WKB_POINT.to_le_bytes());
    empty_pt.extend_from_slice(&f64::NAN.to_le_bytes());
    empty_pt.extend_from_slice(&f64::NAN.to_le_bytes());
    assert_eq!(decode_wkb(&empty_pt).expect("POINT EMPTY"), None);
    assert_eq!(wkb_raw_bbox(&empty_pt).expect("POINT EMPTY bbox"), None);

    // LINESTRING EMPTY (0 points).
    let mut empty_line = vec![1u8];
    empty_line.extend_from_slice(&WKB_LINESTRING.to_le_bytes());
    empty_line.extend_from_slice(&0u32.to_le_bytes());
    assert_eq!(decode_wkb(&empty_line).expect("LINESTRING EMPTY"), None);
    assert_eq!(
        wkb_raw_bbox(&empty_line).expect("LINESTRING EMPTY bbox"),
        None
    );
}

#[test]
fn wkb_crs_round_trip_and_malformed_oom_guard() {
    let utm37 = CrsSpec::from_epsg(32637).expect("UTM 37N");
    let pt = GeoPoint::new(47.2357, 39.7015);
    let geom = GeoJsonGeometry::Point(pt);
    let wkb = encode_wkb_with_crs(&geom, &utm37).expect("encode UTM WKB");
    let raw_bbox = wkb_raw_bbox(&wkb).expect("raw bbox").expect("some");
    // UTM easting should be ~553 km, northing ~5,231 km.
    assert!(raw_bbox[0] > 400_000.0 && raw_bbox[1] > 5_000_000.0);

    let back = decode_wkb_with_crs(&wkb, &utm37)
        .expect("decode UTM WKB")
        .expect("point");
    let GeoJsonGeometry::Point(back_pt) = back else {
        panic!("expected Point");
    };
    assert!(ground_m((back_pt.lat, back_pt.lon), (pt.lat, pt.lon)) < 0.01);

    // Malformed WKB claiming u32::MAX points must reject immediately as Truncated (no OOM).
    let mut evil = vec![1u8];
    evil.extend_from_slice(&WKB_LINESTRING.to_le_bytes());
    evil.extend_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(decode_wkb(&evil), Err(WkbError::Truncated));
    assert_eq!(wkb_raw_bbox(&evil), Err(WkbError::Truncated));

    // Invalid byte order tag rejected cleanly.
    assert_eq!(
        decode_wkb(&[2u8, 1, 0, 0, 0]),
        Err(WkbError::InvalidByteOrder(2))
    );
}
