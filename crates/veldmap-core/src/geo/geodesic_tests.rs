use super::*;
use crate::geo::{CustomTmParams, DatumPreset, LinearUnit, Projection, Ring, US_SURVEY_FOOT_M};

#[test]
fn karney_inverse_matches_reference_geodesic_distance() {
    // GeographicLib README example: LAX (34.095925, -118.2884237) to Tallinn (59.4323439, 24.7341649)
    let d = geodesic_distance_m(34.095_925, -118.288_423_7, 59.432_343_9, 24.734_164_9);
    assert!(
        (d - 9_094_718.727_5).abs() < 1e-2,
        "expected ~9,094,718.73 m, got {d}"
    );
    let inv = geodesic_inverse(34.095_925, -118.288_423_7, 59.432_343_9, 24.734_164_9);
    assert!((inv.distance_m - d).abs() < 1e-6);
}

#[test]
fn polygon_area_matches_unit_degree_square() {
    let outer = vec![
        GeoPoint::new(0.0, 0.0),
        GeoPoint::new(0.0, 1.0),
        GeoPoint::new(1.0, 1.0),
        GeoPoint::new(1.0, 0.0),
    ];
    let m = ring_perimeter_and_area(&outer);
    assert!((m.area_m2 - 12_308_778_361.47).abs() < 1.0);
    assert!((m.perimeter_m - 443_770.917).abs() < 0.05);

    // Reversed winding yields identical unsigned area.
    let mut rev = outer.clone();
    rev.reverse();
    let m_rev = ring_perimeter_and_area(&rev);
    assert!((m_rev.area_m2 - m.area_m2).abs() < 1e-3);

    // Hole subtraction in polygon_area_m2.
    let poly_no_hole = Polygon {
        exterior: Ring { points: outer },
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

#[test]
fn sample_geodesic_arc_densifies_long_segments() {
    let pts = sample_geodesic_arc(GeoPoint::new(0.0, 0.0), GeoPoint::new(0.0, 20.0), 2.0);
    assert!(pts.len() >= 11);
    assert_eq!(pts.first().copied(), Some(GeoPoint::new(0.0, 0.0)));
    assert_eq!(pts.last().copied(), Some(GeoPoint::new(0.0, 20.0)));
}

#[test]
fn planar_shoelace_area_scales_linear_units_subtracts_holes_and_rejects_geographic() {
    // Geographic CRS returns None for planar area.
    let wgs84 = CrsSpec::wgs84();
    assert!(
        planar_ring_perimeter_and_area(&[(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)], &wgs84)
            .is_none()
    );

    // UTM metres with large false easting/northing: 100 m x 200 m = 20,000 m²
    // minus 50 m x 50 m hole = 17,500 m².
    let utm37 = CrsSpec::from_epsg(32637).expect("UTM 37N");
    let ext = [
        (500_000.0, 5_200_000.0),
        (500_100.0, 5_200_000.0),
        (500_100.0, 5_200_200.0),
        (500_000.0, 5_200_200.0),
    ];
    let hole = [
        (500_025.0, 5_200_025.0),
        (500_025.0, 5_200_075.0),
        (500_075.0, 5_200_075.0),
        (500_075.0, 5_200_025.0),
    ];
    let m = planar_polygon_measurement(&ext, &[&hole], &utm37).expect("planar UTM");
    assert!((m.area_m2 - 17_500.0).abs() < 1e-6);
    assert!((m.perimeter_m - 600.0).abs() < 1e-6);
    assert!(m.warning.is_none());

    // International feet (0.3048 m/ft) custom TM: 1000 ft x 1000 ft = 1e6 * 0.3048² m².
    let ft_proj = CustomTmParams {
        name: "Survey Feet TM".to_string(),
        datum: DatumPreset::Wgs84,
        central_meridian_deg: -75.0,
        origin_lat_deg: 40.0,
        scale: 0.9999,
        false_easting_m: 100_000.0,
        false_northing_m: 0.0,
        unit: LinearUnit::InternationalFoot,
    }
    .to_projection()
    .expect("custom ft TM");
    let ft_crs = CrsSpec::Projected(ft_proj);
    let sq_ft = [(0.0, 0.0), (1000.0, 0.0), (1000.0, 1000.0), (0.0, 1000.0)];
    let m_ft = planar_ring_perimeter_and_area(&sq_ft, &ft_crs).expect("planar ft");
    let expected_m2 = 1_000_000.0 * 0.3048 * 0.3048;
    assert!((m_ft.area_m2 - expected_m2).abs() < 1e-4);
    assert!((m_ft.perimeter_m - 4000.0 * 0.3048).abs() < 1e-4);
    assert!(m_ft.warning.is_none());

    // US Survey Feet via EPSG:2227 (Proj4Projection).
    let us_ft_crs = CrsSpec::from_epsg(2227).expect("EPSG:2227");
    let m_usft = planar_ring_perimeter_and_area(&sq_ft, &us_ft_crs).expect("planar ftUS");
    let expected_usft_m2 = 1_000_000.0 * US_SURVEY_FOOT_M * US_SURVEY_FOOT_M;
    assert!((m_usft.area_m2 - expected_usft_m2).abs() < 1e-1);
    assert!(m_usft.warning.is_none());
}

#[test]
fn planar_area_flags_web_mercator_distortion_on_both_builtin_and_wkt_proj4() {
    // 0.1° x 0.1° parcel at 60°N: Web Mercator exaggerates area by ~sec²(60°) = 4x!
    let poly = Polygon::new(Ring {
        points: vec![
            GeoPoint::new(60.0, 10.0),
            GeoPoint::new(60.0, 10.1),
            GeoPoint::new(60.1, 10.1),
            GeoPoint::new(60.1, 10.0),
        ],
    });
    let geom = GeoJsonGeometry::Polygon(poly.clone());
    let geodesic_m2 = geodesic_geometry_area_m2(&geom).expect("geodesic polygon area");

    // 1) In-house Projection::WebMercator (EPSG:3857).
    let wm_builtin = CrsSpec::from_epsg(3857).expect("EPSG:3857");
    let m_builtin = planar_geometry_area_m2(&geom, &wm_builtin).expect("planar 3857");
    assert_eq!(
        m_builtin.warning,
        Some(PlanarAreaWarning::WebMercatorDistortion)
    );
    let ratio = m_builtin.area_m2 / geodesic_m2;
    assert!(
        (ratio - 4.0).abs() < 0.1,
        "expected ~4x Web Mercator area distortion at 60N, got ratio={ratio}"
    );

    // 2) WKT-loaded Proj4Projection for EPSG:3857 (ESRI Auxiliary Sphere WKT).
    let esri_3857_wkt = concat!(
        r#"PROJCS["WGS_1984_Web_Mercator_Auxiliary_Sphere",GEOGCS["GCS_WGS_1984","#,
        r#"DATUM["D_WGS_1984",SPHEROID["WGS_1984",6378137.0,298.257223563]],"#,
        r#"PRIMEM["Greenwich",0.0],UNIT["Degree",0.0174532925199433]],"#,
        r#"PROJECTION["Mercator_Auxiliary_Sphere"],PARAMETER["False_Easting",0.0],"#,
        r#"PARAMETER["False_Northing",0.0],PARAMETER["Central_Meridian",0.0],"#,
        r#"PARAMETER["Standard_Parallel_1",0.0],PARAMETER["Auxiliary_Sphere_Type",0.0],"#,
        r#"UNIT["Meter",1.0]]"#,
    );
    let wm_wkt = CrsSpec::from_wkt(esri_3857_wkt).expect("ESRI 3857 WKT");
    assert!(matches!(wm_wkt, CrsSpec::Projected(Projection::Proj4(_))));
    let m_wkt = planar_wgs84_polygon_measurement(&poly, &wm_wkt).expect("planar WKT 3857");
    assert_eq!(
        m_wkt.warning,
        Some(PlanarAreaWarning::WebMercatorDistortion)
    );
    assert!((m_wkt.area_m2 - m_builtin.area_m2).abs() / m_builtin.area_m2 < 1e-2);

    // 3) UTM 32N at 60°N agrees closely with WGS84 geodesic area (< 0.2% difference) with no warning.
    let utm32 = CrsSpec::from_epsg(32632).expect("UTM 32N");
    let m_utm = planar_geometry_area_m2(&geom, &utm32).expect("planar UTM 32N");
    assert!(m_utm.warning.is_none());
    assert!(
        (m_utm.area_m2 - geodesic_m2).abs() / geodesic_m2 < 0.002,
        "UTM planar area should match geodesic area closely: planar={}, geodesic={}",
        m_utm.area_m2,
        geodesic_m2
    );
}
