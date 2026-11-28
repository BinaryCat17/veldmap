use super::*;
use crate::geo::ground_m;

#[test]
fn rejects_geocentric_and_non_finite_coordinates() {
    assert!(matches!(
        Proj4Projection::from_proj_string("+proj=geocent +datum=WGS84", None),
        Err(CrsError::InvalidProj(_))
    ));
    assert!(matches!(
        Proj4Projection::from_epsg(4978),
        Err(CrsError::InvalidProj(_))
    ));

    let proj = Proj4Projection::from_epsg(3035).expect("EPSG:3035");
    let (lat, lon) = proj.to_wgs84_geodetic(f64::NAN, 0.0);
    assert!(lat.is_nan() && lon.is_nan());
    let (x, y) = proj.transform_from_wgs84_geodetic(f64::INFINITY, 10.0);
    assert!(x.is_nan() && y.is_nan());
}

#[test]
fn nad27_rewrite_falls_back_with_grid_shift_warning_and_round_trips() {
    let rewritten =
        rewrite_missing_nadgrid_proj("+proj=utm +zone=10 +datum=NAD27 +nadgrids=conus +no_defs");
    assert!(rewritten.contains("+ellps=clrk66"));
    assert!(rewritten.contains("+towgs84=-8,160,176"));
    assert!(!rewritten.contains("+nadgrids=conus"));

    // Preserves explicit +towgs84 and +nadgrids=@null.
    let with_null =
        rewrite_missing_nadgrid_proj("+proj=merc +datum=NAD27 +towgs84=1,2,3 +nadgrids=@null");
    assert!(with_null.contains("+towgs84=1,2,3"));
    assert!(!with_null.contains("+towgs84=-8,160,176"));
    assert!(with_null.contains("+nadgrids=@null"));

    let nad27 = Proj4Projection::from_epsg(26710).expect("NAD27 UTM 10N");
    assert!(matches!(
        nad27.datum_warning(),
        Some(DatumWarning::GridShiftRecommended { .. })
    ));
    let (e, n) = nad27.transform_from_wgs84_geodetic(37.7749, -122.4194);
    let back = nad27.to_wgs84_geodetic(e, n);
    assert!(ground_m(back, (37.7749, -122.4194)) < 1.0);
}

#[test]
fn detects_unshifted_foreign_ellipsoid_and_wkt_datum_warnings() {
    let bessel = Proj4Projection::from_proj_string("+proj=utm +zone=32 +ellps=bessel", None)
        .expect("bessel UTM");
    assert!(matches!(
        bessel.datum_warning(),
        Some(DatumWarning::UnshiftedForeignDatum { .. })
    ));

    let plate_fixed = Proj4Projection::from_epsg(3035).expect("EPSG:3035");
    assert!(matches!(
        plate_fixed.datum_warning(),
        Some(DatumWarning::GridShiftRecommended { .. })
    ));

    // ITRF/WGS84 WKT stays warning-free; unshifted non-ITRF WKT warns.
    let wgs84_wkt = concat!(
        r#"GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563]],"#,
        r#"PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433]]"#,
    );
    let wgs = Proj4Projection::from_wkt(wgs84_wkt).expect("WGS84 WKT");
    assert!(wgs.is_geographic());
    assert_eq!(wgs.datum_warning(), None);

    let foreign_wkt = concat!(
        r#"GEOGCS["Pulkovo 1942",DATUM["Pulkovo_1942","#,
        r#"SPHEROID["Krassowsky 1940",6378245,298.3]],"#,
        r#"PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433]]"#,
    );
    let foreign = Proj4Projection::from_wkt(foreign_wkt).expect("foreign WKT");
    assert!(matches!(
        foreign.datum_warning(),
        Some(DatumWarning::UnshiftedForeignDatum { .. })
    ));

    // PartialEq must distinguish identical proj/label instances whose warnings differ.
    let mut without_warning =
        Proj4Projection::from_proj_string(&foreign.proj_string, Some(foreign.label.clone()))
            .expect("rebuild proj without WKT warning");
    without_warning.warning = None;
    assert_ne!(foreign, without_warning);
}

#[test]
fn geographic_methods_preserve_lat_lon_axis_order_and_reject_non_finite() {
    let pulkovo = Proj4Projection::from_proj_string(
        "+proj=longlat +ellps=krass +towgs84=23.57,-140.95,-79.8,0,0.35,0.79,-0.22 +no_defs",
        Some("Pulkovo 1942".to_string()),
    )
    .expect("Pulkovo 1942 geographic");
    assert!(pulkovo.is_geographic());

    let src = (55.7558, 37.6173);
    let wgs = pulkovo.geographic_to_wgs84(src.0, src.1);
    assert!(ground_m(wgs, src) > 50.0 && ground_m(wgs, src) < 500.0);
    let back = pulkovo.geographic_from_wgs84(wgs.0, wgs.1);
    assert!(ground_m(back, src) < 0.01);

    let (bad_lat, bad_lon) = pulkovo.geographic_to_wgs84(f64::NAN, 37.0);
    assert!(bad_lat.is_nan() && bad_lon.is_nan());
    let (bad_lat2, bad_lon2) = pulkovo.geographic_from_wgs84(55.0, f64::INFINITY);
    assert!(bad_lat2.is_nan() && bad_lon2.is_nan());
}
