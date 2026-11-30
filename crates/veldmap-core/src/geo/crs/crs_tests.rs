use super::*;
use crate::geo::ground_m;

#[test]
fn proj4_epsg_and_wkt_round_trip_and_warn_on_grid_datums() {
    // EPSG:3035 (ETRS89 / LAEA Europe)
    let laea = Projection::from_epsg(3035).expect("EPSG:3035");
    let (x, y) = laea.from_geodetic(52.52, 13.405);
    let back = laea.to_geodetic(x, y);
    assert!(ground_m(back, (52.52, 13.405)) < 0.05);

    // EPSG:3413 (WGS84 / Polar Stereographic North)
    let polar = Projection::from_epsg(3413).expect("EPSG:3413");
    let (px, py) = polar.from_geodetic(78.22, 15.63);
    let pback = polar.to_geodetic(px, py);
    assert!(ground_m(pback, (78.22, 15.63)) < 0.05);

    // WKT1 Lambert Conformal Conic (NAD83 Massachusetts)
    let wkt1 = concat!(
        r#"PROJCS["NAD83 / Massachusetts Mainland",GEOGCS["NAD83","#,
        r#"DATUM["North_American_Datum_1983",SPHEROID["GRS 1980",6378137,298.257222101,"#,
        r#"AUTHORITY["EPSG","7019"]],AUTHORITY["EPSG","6269"]],PRIMEM["Greenwich",0,"#,
        r#"AUTHORITY["EPSG","8901"]],UNIT["degree",0.01745329251994328,"#,
        r#"AUTHORITY["EPSG","9122"]],AUTHORITY["EPSG","4269"]],UNIT["metre",1,"#,
        r#"AUTHORITY["EPSG","9001"]],PROJECTION["Lambert_Conformal_Conic_2SP"],"#,
        r#"PARAMETER["standard_parallel_1",42.68333333333333],"#,
        r#"PARAMETER["standard_parallel_2",41.71666666666667],"#,
        r#"PARAMETER["latitude_of_origin",41],PARAMETER["central_meridian",-71.5],"#,
        r#"PARAMETER["false_easting",200000],PARAMETER["false_northing",750000],"#,
        r#"AUTHORITY["EPSG","26986"]]"#,
    );
    let spec = CrsSpec::from_wkt(wkt1).expect("WKT1 LCC");
    assert!(matches!(
        spec.datum_warning(),
        Some(DatumWarning::GridShiftRecommended { .. })
    ));
    let CrsSpec::Projected(lcc) = spec else {
        panic!("expected projected CRS");
    };
    let (lx, ly) = lcc.from_geodetic(42.36, -71.06);
    let lback = lcc.to_geodetic(lx, ly);
    assert!(ground_m(lback, (42.36, -71.06)) < 0.05);

    // Searchable presets find curated, regional MSK-61 code labels, and catalog EPSG codes.
    let hits = search_crs_presets("32637", 10);
    assert!(hits.iter().any(|p| p.epsg == 32637));
    let msk_hits = search_crs_presets("msk-61:z1", 10);
    assert!(msk_hits.iter().any(|p| p.epsg == 6_336_101));
    let catalog_hits = search_crs_presets("26911", 10);
    assert!(
        catalog_hits
            .iter()
            .any(|p| p.epsg == 26911 && p.name.contains("crs-definitions"))
    );
    assert!(search_crs_presets("26911", 0).is_empty());
}

#[test]
fn crs_guards_geocentric_nad27_sphere_foreign_ellipsoids_and_named_custom_tm() {
    // 3D geocentric CRS (EPSG:4978) must be rejected via CrsSpec::from_epsg.
    assert!(CrsSpec::from_epsg(4978).is_err());

    // NAD27 (missing NADCON grids) resolves through CrsSpec with GridShiftRecommended.
    let nad27 = CrsSpec::from_epsg(26710).expect("NAD27 UTM 10N fallback");
    assert!(matches!(nad27, CrsSpec::Projected(_)));
    assert!(matches!(
        nad27.datum_warning(),
        Some(DatumWarning::GridShiftRecommended { .. })
    ));

    // ETRS89 / RGF93 plate-fixed presets emit GridShiftRecommended consistently with EPSG:4258.
    for code in [3035, 25832, 2154] {
        let spec = CrsSpec::from_epsg(code).expect("ETRS89/RGF93 CRS");
        assert!(
            matches!(
                spec.datum_warning(),
                Some(DatumWarning::GridShiftRecommended { .. })
            ),
            "EPSG:{code} should emit GridShiftRecommended"
        );
    }

    // EPSG:4055 (Popular Visualisation Sphere) must NOT be mislabeled WGS 84.
    let sphere = CrsSpec::from_epsg(4055).expect("EPSG:4055");
    assert!(!sphere.label().contains("WGS 84"));

    // CustomTmParams::to_projection preserves user-supplied name in label().
    let params = CustomTmParams {
        name: "MSK-77 Test".to_string(),
        ..CustomTmParams::default()
    };
    let proj = params.to_projection().expect("valid custom TM");
    assert_eq!(proj.label(), "MSK-77 Test");
}

#[test]
fn parse_text_and_from_proj_string_labeled_classify_inputs_cleanly() {
    // Unified parse_text detects WKT vs PROJ/EPSG and preserves InvalidWkt on broken WKT.
    assert!(looks_like_wkt("\u{FEFF}  geogcs[\"WGS 84\"]"));
    assert!(!looks_like_wkt("+proj=utm +zone=37 +datum=WGS84"));
    let (crs, kind) = CrsSpec::parse_text("EPSG:32637").expect("EPSG shorthand");
    assert_eq!(kind, CrsTextKind::Epsg(32637));
    assert!(crs.label().contains("32637"));
    let (_, proj_kind) =
        CrsSpec::parse_text("+proj=utm +zone=37 +datum=WGS84 +units=m +no_defs").expect("PROJ");
    assert_eq!(proj_kind, CrsTextKind::Proj);
    let err = CrsSpec::parse_text("PROJCS[\"Broken\"").expect_err("malformed WKT");
    assert!(matches!(err, CrsError::InvalidWkt(_)));

    // Labeled PROJ.4 construction preserves explicit label for projected and geographic CRSs.
    let labeled = CrsSpec::from_proj_string_labeled(
        "+proj=merc +lon_0=0 +k_0=1 +x_0=0 +y_0=0 +datum=WGS84 +no_defs",
        Some("Custom Mercator".to_string()),
    )
    .expect("labeled PROJ");
    assert!(matches!(labeled, CrsSpec::Projected(_)));
    assert_eq!(labeled.label(), "Custom Mercator");
}

#[test]
fn crs_spec_unified_reprojection_linear_units_and_web_mercator_detection() {
    use crate::geo::GeoPoint;

    // Geographic WGS84: (lon, lat) round-trip and None linear unit.
    let wgs84 = CrsSpec::wgs84();
    assert!(wgs84.linear_unit_to_metres().is_none());
    assert!(!wgs84.is_web_mercator());
    assert_eq!(wgs84.standard_epsg(), Some(4326));
    let pt = GeoPoint::new(47.2357, 39.7015);
    let (lon, lat) = wgs84.from_wgs84(pt).expect("WGS84 from_wgs84");
    assert!((lon - pt.lon).abs() < 1e-12 && (lat - pt.lat).abs() < 1e-12);
    let back = wgs84.to_wgs84(lon, lat).expect("WGS84 to_wgs84");
    assert!((back.lat - pt.lat).abs() < 1e-12 && (back.lon - pt.lon).abs() < 1e-12);

    // Foreign-datum geographic (EPSG:4284 Pulkovo 1942) shifts round-trip cleanly.
    let sk42 = CrsSpec::from_epsg(4284).expect("EPSG:4284");
    assert!(sk42.linear_unit_to_metres().is_none());
    let (sk_lon, sk_lat) = sk42.from_wgs84(pt).expect("SK42 from_wgs84");
    assert!((sk_lon - pt.lon).abs() > 1e-5);
    let sk_back = sk42.to_wgs84(sk_lon, sk_lat).expect("SK42 to_wgs84");
    assert!(ground_m((sk_back.lat, sk_back.lon), (pt.lat, pt.lon)) < 0.05);

    // Projected UTM 37N (in-house Transverse Mercator, metres).
    let utm37 = CrsSpec::from_epsg(32637).expect("EPSG:32637");
    assert_eq!(utm37.linear_unit_to_metres(), Some(1.0));
    assert!(!utm37.is_web_mercator());
    let (ux, uy) = utm37.from_wgs84(pt).expect("UTM from_wgs84");
    let utm_back = utm37.to_wgs84(ux, uy).expect("UTM to_wgs84");
    assert!(ground_m((utm_back.lat, utm_back.lon), (pt.lat, pt.lon)) < 0.01);

    // Projected CRS in US Survey Feet (EPSG:2227 NAD83 / California zone 3 ftUS).
    let ca_ft = CrsSpec::from_epsg(2227).expect("EPSG:2227");
    let unit_m = ca_ft.linear_unit_to_metres().expect("ftUS linear unit");
    assert!((unit_m - US_SURVEY_FOOT_M).abs() < 1e-6);
    assert!(!ca_ft.is_web_mercator());

    // Web Mercator detection: in-house Projection::WebMercator AND WKT-loaded Proj4Projection.
    let wm_in_house = CrsSpec::from_epsg(3857).expect("EPSG:3857");
    assert!(wm_in_house.is_web_mercator());
    assert_eq!(wm_in_house.linear_unit_to_metres(), Some(1.0));
    // Polar latitude ±90° must return None on strict Web Mercator from_wgs84.
    assert!(wm_in_house.from_wgs84(GeoPoint::new(90.0, 0.0)).is_none());

    let wkt_3857 = concat!(
        r#"PROJCS["WGS 84 / Pseudo-Mercator",GEOGCS["WGS 84","#,
        r#"DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563]],"#,
        r#"PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433]],"#,
        r#"PROJECTION["Mercator_1SP"],PARAMETER["central_meridian",0],"#,
        r#"PARAMETER["scale_factor",1],PARAMETER["false_easting",0],"#,
        r#"PARAMETER["false_northing",0],UNIT["metre",1],"#,
        r#"EXTENSION["PROJ4","+proj=merc +a=6378137 +b=6378137 +lat_ts=0 +lon_0=0 +x_0=0 +y_0=0 +k=1 +units=m +nadgrids=@null +wktext +no_defs"]]"#,
    );
    let wm_wkt = CrsSpec::from_wkt(wkt_3857).expect("WKT EPSG:3857");
    assert!(
        matches!(wm_wkt, CrsSpec::Projected(Projection::Proj4(_))),
        "WKT EPSG:3857 should load through Proj4Projection"
    );
    assert!(
        wm_wkt.is_web_mercator(),
        "WKT-loaded EPSG:3857 must be detected as Web Mercator"
    );

    // Standard ellipsoidal Mercator (EPSG:3395) is NOT Spherical Web Mercator.
    let ellps_merc = CrsSpec::from_proj_string_labeled(
        "+proj=merc +lon_0=0 +k=1 +x_0=0 +y_0=0 +datum=WGS84 +units=m +no_defs",
        Some("WGS 84 / World Mercator".to_string()),
    )
    .expect("ellipsoidal Mercator");
    assert!(!ellps_merc.is_web_mercator());
}
