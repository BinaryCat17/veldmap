use super::*;
use crate::geo::crs::CrsSpec;
use crate::geo::crs::{Projection, System};
use crate::geo::geodesy;

#[test]
fn projected_and_axial_tie_grid_fraction_inverse_round_trip() {
    let utm37 = Projection::from(System::utm(37, true));
    let frame = Frame::projected_bounds(utm37, 500_000.0, 5_200_000.0, 510_000.0, 5_210_000.0)
        .expect("valid projected frame");
    let (lat, lon) = frame.geodetic(0.37, 0.64);
    let (fx, fy) = frame.fraction_at(lat, lon).expect("inside projected frame");
    assert!((fx - 0.37).abs() < 1e-7);
    assert!((fy - 0.64).abs() < 1e-7);
    assert!(frame.fraction_at(0.0, 0.0).is_none());

    let ties = [
        Tie {
            fx: 0.0,
            fy: 0.0,
            lat: 48.0,
            lon: 39.0,
        },
        Tie {
            fx: 1.0,
            fy: 0.0,
            lat: 48.0,
            lon: 41.0,
        },
        Tie {
            fx: 0.0,
            fy: 1.0,
            lat: 46.0,
            lon: 39.0,
        },
        Tie {
            fx: 1.0,
            fy: 1.0,
            lat: 46.0,
            lon: 41.0,
        },
    ];
    let grid = TieGrid::new(&ties).expect("valid axial grid");
    assert!(grid.is_axial());
    let gframe = Frame::from_grid_with_crs(grid, None);
    let (glat, glon) = gframe.geodetic(0.25, 0.75);
    let (gfx, gfy) = gframe.fraction_at(glat, glon).expect("inside tie grid");
    assert!((gfx - 0.25).abs() < 1e-9);
    assert!((gfy - 0.75).abs() < 1e-9);
    assert!(gframe.fraction_at(50.0, 40.0).is_none());
}

#[test]
fn non_axial_tie_grid_extrapolates_pixel_is_point_borders_and_unwinds_antimeridian() {
    // 3x3 rotated / skewed swath straddling the antimeridian with inset ties
    // (simulating PixelIsPoint half-pixel inset).
    let mut ties = Vec::new();
    let fxs = [0.05, 0.5, 0.95];
    let fys = [0.05, 0.5, 0.95];
    for &fy in &fys {
        for &fx in &fxs {
            let lat = 10.0 - 4.0 * fy + 0.4 * fx;
            let raw_lon = 178.0 + 4.0 * fx + 0.5 * fy;
            let wrapped_lon = if raw_lon > 180.0 {
                raw_lon - 360.0
            } else {
                raw_lon
            };
            ties.push(Tie {
                fx,
                fy,
                lat,
                lon: wrapped_lon,
            });
        }
    }
    let grid = TieGrid::new(&ties).expect("valid non-axial antimeridian grid");
    assert!(grid.is_dense());
    assert!(!grid.is_axial());
    let frame = Frame::from_grid_with_crs(grid, None);

    // Interior and extrapolated border points (fx = 0.01, fy = 0.98) must round-trip.
    for (fx, fy) in [(0.5, 0.5), (0.2, 0.8), (0.01, 0.02), (0.99, 0.98)] {
        let (lat, lon) = frame.geodetic(fx, fy);
        let wrapped = geodesy::unwind(0.0, lon);
        let (inv_x, inv_y) = frame
            .fraction_at(lat, wrapped)
            .unwrap_or_else(|| panic!("expected hit at ({fx}, {fy}) -> ({lat}, {wrapped})"));
        assert!((inv_x - fx).abs() < 1e-5, "fx={fx}, inv_x={inv_x}");
        assert!((inv_y - fy).abs() < 1e-5, "fy={fy}, inv_y={inv_y}");
    }
}

#[test]
fn global_quad_preserves_360_span_and_centers_footprint_away_from_antimeridian() {
    let global = Frame::quad([
        (80.0, -180.0),
        (80.0, 180.0),
        (-80.0, 180.0),
        (-80.0, -180.0),
    ])
    .expect("global 360 quad");
    assert!(global.axial());
    assert!(global.measurable());
    let (lat_mid, lon_mid) = global.geodetic(0.5, 0.5);
    assert!(lat_mid.abs() < 1e-9);
    assert!(lon_mid.abs() < 1e-9);

    let bounds = global.footprint_bounds().expect("global bounds");
    assert!(
        bounds.lon.abs() < 1.0,
        "global footprint should center near lon=0, got {}",
        bounds.lon
    );
    assert!(bounds.radius_deg > 120.0);

    // Round-trip at +90 deg and -90 deg.
    let (fx_e, fy_e) = global.fraction_at(0.0, 90.0).expect("east hemisphere");
    assert!((fx_e - 0.75).abs() < 1e-6 && (fy_e - 0.5).abs() < 1e-6);
    let (fx_w, fy_w) = global.fraction_at(0.0, -90.0).expect("west hemisphere");
    assert!((fx_w - 0.25).abs() < 1e-6 && (fy_w - 0.5).abs() < 1e-6);
}

#[test]
fn web_mercator_antimeridian_fraction_at_and_anisotropic_sharpest_level() {
    // WebMercator raster spanning [+170 deg, +190 deg] easting.
    let (x0, y1) = Projection::WebMercator.from_geodetic(10.0, 170.0);
    let (x1, y0) = Projection::WebMercator.from_geodetic(-10.0, 190.0);
    let wm = Frame::projected_bounds(Projection::WebMercator, x0, y0, x1, y1)
        .expect("antimeridian WebMercator");
    assert!(wm.axial());

    // Probe at -175 deg (equivalent to +185 deg -> fx = 0.75).
    let (fx, fy) = wm.fraction_at(0.0, -175.0).expect("antimeridian hit");
    assert!((fx - 0.75).abs() < 1e-6, "fx={fx}");
    assert!((fy - 0.5).abs() < 1e-6, "fy={fy}");

    // High-latitude geographic raster where vertical m/px is ~5x coarser
    // than horizontal m/px: sharpest_level must respect the finer axis.
    let polar_band =
        Frame::quad([(82.0, 0.0), (82.0, 4.0), (78.0, 4.0), (78.0, 0.0)]).expect("polar band");
    let (mpp_x, mpp_y) = polar_band.pixel_size_m(1000, 1000).expect("pixel size");
    assert!(mpp_y > mpp_x * 4.0);
    // Viewport GSD between mpp_x and mpp_y should pick level 0 based on finer mpp_x.
    assert_eq!(polar_band.sharpest_level(1000, 1000, mpp_x * 1.1, 4), 0);
}

#[test]
fn invalid_epsg_and_degenerate_frames_are_rejected() {
    assert!(CrsSpec::from_epsg(999_999).is_err());
    let utm37 = CrsSpec::from_epsg(32637).expect("EPSG:32637");
    assert!(
        Frame::from_crs_pixel_affine(
            &utm37,
            [0.0, 0.0, 500_000.0, 0.0, -10.0, 5_000_000.0],
            64,
            64
        )
        .is_none()
    );
    assert!(
        Frame::quad([(10.0, 0.0), (10.0, 5.0), (10.0, 5.0), (10.0, 0.0)]).is_none(),
        "zero-height quad must be rejected"
    );
    assert!(
        TieGrid::new(&[
            Tie {
                fx: 0.0,
                fy: 0.0,
                lat: 95.0,
                lon: 0.0,
            },
            Tie {
                fx: 1.0,
                fy: 0.0,
                lat: 95.0,
                lon: 10.0,
            },
            Tie {
                fx: 0.0,
                fy: 1.0,
                lat: 85.0,
                lon: 0.0,
            },
            Tie {
                fx: 1.0,
                fy: 1.0,
                lat: 85.0,
                lon: 10.0,
            },
        ])
        .is_none(),
        "out-of-range latitude ties must be rejected"
    );
}

#[test]
fn web_mercator_fraction_at_rejects_polar_caps() {
    let (x0, y1) = Projection::WebMercator.from_geodetic(85.05112878, -180.0);
    let (x1, y0) = Projection::WebMercator.from_geodetic(-85.05112878, 180.0);
    let global_wm =
        Frame::projected_bounds(Projection::WebMercator, x0, y0, x1, y1).expect("global 3857");

    // Interior points stay valid.
    assert!(global_wm.fraction_at(0.0, 0.0).is_some());
    assert!(global_wm.fraction_at(85.0, 10.0).is_some());
    assert!(global_wm.fraction_at(-85.0, -10.0).is_some());

    // Polar caps beyond the Web Mercator extent must never produce phantom hits.
    for lat in [85.1, 88.0, 89.9, 90.0, -85.1, -88.0, -90.0] {
        assert!(
            global_wm.fraction_at(lat, 0.0).is_none(),
            "expected no WebMercator hit at lat={lat}"
        );
    }
}

#[test]
fn pole_touching_pixel_is_point_tie_grid_is_measurable_and_clamps_outer_half_pixel() {
    // 3601x1801 global PixelIsPoint lattice with pixel centers at ±90 deg and ±180 deg.
    let (w, h) = (3601.0_f64, 1801.0_f64);
    let (fx0, fx1) = (0.5 / w, (w - 0.5) / w);
    let (fy0, fy1) = (0.5 / h, (h - 0.5) / h);
    let ties = [
        Tie {
            fx: fx0,
            fy: fy0,
            lat: 90.0,
            lon: -180.0,
        },
        Tie {
            fx: fx1,
            fy: fy0,
            lat: 90.0,
            lon: 180.0,
        },
        Tie {
            fx: fx0,
            fy: fy1,
            lat: -90.0,
            lon: -180.0,
        },
        Tie {
            fx: fx1,
            fy: fy1,
            lat: -90.0,
            lon: 180.0,
        },
    ];
    let grid = TieGrid::new(&ties).expect("pole-touching PixelIsPoint grid");
    assert!(
        grid.widest_spans_m().0 > 39_000_000.0,
        "midpoint row check should measure equatorial width, got {}",
        grid.widest_spans_m().0
    );
    let frame = Frame::from_grid_with_crs(grid, None);
    assert!(frame.measurable());

    // Outer extrapolated corners clamp cleanly to ±90 deg instead of folding over the pole.
    assert_eq!(frame.geodetic(0.0, 0.0).0, 90.0);
    assert_eq!(frame.geodetic(1.0, 1.0).0, -90.0);

    // Every pixel center retains exact 0.0 deg placement error.
    let (lat_top, lon_left) = frame.geodetic(0.5 / w, 0.5 / h);
    assert!((lat_top - 90.0).abs() < 1e-12);
    assert!((lon_left - -180.0).abs() < 1e-12);
    let (lat_mid, lon_mid) = frame.geodetic(1800.5 / w, 900.5 / h);
    assert!(lat_mid.abs() < 1e-12);
    assert!(lon_mid.abs() < 1e-12);
}

#[test]
fn foreign_datum_geographic_frame_shifts_to_wgs84_and_inverts_cleanly() {
    use super::super::crs::PULKOVO_1942;

    let ties = [
        Tie {
            fx: 0.0,
            fy: 0.0,
            lat: 47.5,
            lon: 39.5,
        },
        Tie {
            fx: 1.0,
            fy: 0.0,
            lat: 47.5,
            lon: 40.0,
        },
        Tie {
            fx: 0.0,
            fy: 1.0,
            lat: 47.0,
            lon: 39.5,
        },
        Tie {
            fx: 1.0,
            fy: 1.0,
            lat: 47.0,
            lon: 40.0,
        },
    ];
    let grid = TieGrid::new(&ties).expect("pulkovo geographic grid");
    let pulkovo = CrsSpec::from_epsg(4284).expect("EPSG:4284");
    assert!(pulkovo.is_geographic());
    let frame = Frame::from_grid_with_crs(grid, Some(&pulkovo));
    assert!(!frame.axial(), "datum-shifted grid is not WGS84-axial");

    let (wgs_lat, wgs_lon) = frame.geodetic(0.5, 0.5);
    let expected = PULKOVO_1942.to_wgs84(47.25, 39.75);
    assert!((wgs_lat - expected.0).abs() < 1e-12);
    assert!((wgs_lon - expected.1).abs() < 1e-12);

    // Must differ from unshifted WGS84 by ~100-130 m
    let unshifted_deg = (wgs_lat - 47.25).hypot(wgs_lon - 39.75);
    assert!(
        unshifted_deg > 5e-4,
        "expected datum shift, got {unshifted_deg} deg"
    );

    // Inverse lookup maps shifted WGS84 coordinates back to (0.5, 0.5).
    let (fx, fy) = frame
        .fraction_at(wgs_lat, wgs_lon)
        .expect("inverse hit on Pulkovo geographic frame");
    assert!((fx - 0.5).abs() < 1e-6);
    assert!((fy - 0.5).abs() < 1e-6);
}

#[test]
fn crs_pixel_affine_geographic_handles_pole_touching_pixel_is_point_and_360_domain() {
    let wgs84 = CrsSpec::from_epsg(4326).expect("EPSG:4326");

    // 3601x1801 PixelIsPoint [-180, 180] x [-90, 90] (0.1 deg spacing):
    // top-left pixel edge sits at (-180.05, +90.05) so pixel (0, 0) center is (-180, +90).
    let affine_pm180 = [0.1, 0.0, -180.05, 0.0, -0.1, 90.05];
    let frame_pm180 = Frame::from_crs_pixel_affine(&wgs84, affine_pm180, 3601, 1801)
        .expect("pole-touching [-180, 180] PixelIsPoint frame");
    assert!(frame_pm180.axial());
    assert!(frame_pm180.measurable());
    let (lat_c0, lon_c0) = frame_pm180.geodetic(0.5 / 3601.0, 0.5 / 1801.0);
    assert!(
        (lat_c0 - 90.0).abs() < 1e-12,
        "top pixel center lat={lat_c0}"
    );
    assert!(
        (lon_c0 - -180.0).abs() < 1e-12,
        "left pixel center lon={lon_c0}"
    );
    // Interior row (row 10 -> lat = +89.0) must not be compressed by pole clamping.
    let (lat_r10, _) = frame_pm180.geodetic(1800.5 / 3601.0, 10.5 / 1801.0);
    assert!((lat_r10 - 89.0).abs() < 1e-12, "row 10 lat={lat_r10}");
    assert_eq!(frame_pm180.geodetic(0.0, 0.0).0, 90.0);
    assert_eq!(frame_pm180.geodetic(1.0, 1.0).0, -90.0);

    // 3601x1801 PixelIsPoint [0, 360] x [-90, 90] (top-left edge lon = -0.05, right edge = 360.05).
    let affine_360 = [0.1, 0.0, -0.05, 0.0, -0.1, 90.05];
    let frame_360 = Frame::from_crs_pixel_affine(&wgs84, affine_360, 3601, 1801)
        .expect("pole-touching [0, 360] PixelIsPoint frame");
    let (lat_r, lon_r) = frame_360.geodetic(3600.5 / 3601.0, 900.5 / 1801.0);
    assert!(lat_r.abs() < 1e-12);
    assert!(
        (lon_r - 360.0).abs() < 1e-12,
        "right pixel center lon={lon_r}"
    );

    // Standard 3600x1800 PixelIsArea [-180, 180] x [-90, 90] retains exact corners.
    let affine_area = [0.1, 0.0, -180.0, 0.0, -0.1, 90.0];
    let frame_area = Frame::from_crs_pixel_affine(&wgs84, affine_area, 3600, 1800)
        .expect("global PixelIsArea frame");
    let (lat_tl, lon_tl) = frame_area.geodetic(0.0, 0.0);
    let (lat_br, lon_br) = frame_area.geodetic(1.0, 1.0);
    assert!((lat_tl - 90.0).abs() < 1e-12 && (lon_tl - -180.0).abs() < 1e-12);
    assert!((lat_br - -90.0).abs() < 1e-12 && (lon_br - 180.0).abs() < 1e-12);
}

#[test]
fn frame_pixel_affine_same_crs_unclamped_and_webmercator_wrap_guard() {
    use crate::geo::{Datum, HelmertConvention, KRASOVSKY, Projection, System};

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

    // Web Mercator frames straddling the antimeridian must fall back to None on direct affine composition.
    let wm = Projection::from_epsg(3857).expect("EPSG:3857");
    let half = 0.5 * wm.x_wrap_period_m().expect("periodic");
    let wm_straddle = Frame::from_pixel_affine(
        wm.clone(),
        [10_000.0, 0.0, half - 50_000.0, 0.0, -10_000.0, 500_000.0],
        20,
        20,
    )
    .expect("straddling WM frame");
    let wm_west = Frame::from_pixel_affine(
        wm,
        [10_000.0, 0.0, -half + 10_000.0, 0.0, -10_000.0, 500_000.0],
        20,
        20,
    )
    .expect("west WM frame");
    assert!(
        wm_straddle
            .pixel_affine_to(20, 20, &wm_west, 20, 20)
            .is_none(),
        "antimeridian-straddling WebMercator frames must not compose an unwrapped direct affine"
    );
}

#[test]
fn global_subdivided_geographic_tie_grid_recovers_exact_affine_and_position_vector_pulkovo_matches()
{
    use crate::geo::binding::{ExportCrs, FrameExportGeoref, SingletonAxisPolicy, Tie, TieGrid};
    use crate::geo::crs::{CrsSpec, Datum, PULKOVO_1942, Projection, System};

    // Global 360x180 EPSG:4326 raster: sample_geographic_affine_pixels subdivides
    // lon > 170 deg into > 2x2 nodes, yet recover_pixel_affine must recover the
    // exact affine rather than falsely classifying it as DenseTieGrid.
    let affine = [1.0, 0.0, -180.0, 0.0, -1.0, 90.0];
    let samples = TieGrid::sample_geographic_affine_pixels(
        affine,
        360,
        180,
        0.0,
        SingletonAxisPolicy::ValidateAndClamp,
    )
    .expect("valid samples");
    let ties: Vec<Tie> = samples
        .into_iter()
        .map(|s| Tie {
            fx: s.px / 360.0,
            fy: s.py / 180.0,
            lat: s.lat,
            lon: s.lon,
        })
        .collect();
    let grid = TieGrid::new(&ties).expect("valid subdivided tie grid");
    assert!(
        grid.is_dense(),
        "global >170 deg geographic tie grid must subdivide into > 2x2 nodes"
    );
    let crs = CrsSpec::from_epsg(4326).expect("EPSG:4326");
    let frame = Frame::from_grid_with_crs(grid, Some(&crs));
    match frame.export_georef(360, 180) {
        FrameExportGeoref::Affine {
            crs: ExportCrs::GeographicEpsg { code: 4326, .. },
            pixel_affine,
        } => {
            for (got, exp) in pixel_affine.iter().zip(affine.iter()) {
                assert!((got - exp).abs() < 1e-9, "got={got}, exp={exp}");
            }
        }
        other => panic!("expected global geographic affine export, got {other:?}"),
    }

    // PositionVector Pulkovo 1942 (as parsed from GeogTOWGS84GeoKey) must match
    // CoordinateFrame PULKOVO_1942 in standard_epsg(), label(), and to_wkt1().
    let pulkovo_pv = Datum::from_towgs84(PULKOVO_1942.ellipsoid, PULKOVO_1942.to_towgs84());
    assert_ne!(pulkovo_pv, PULKOVO_1942);
    assert!(pulkovo_pv.same_datum(&PULKOVO_1942));

    let Projection::Transverse { system: gk7, .. } = Projection::from_epsg(28407).expect("GK 7")
    else {
        panic!("expected GK 7 Transverse");
    };
    let gk7_pv = System {
        datum: pulkovo_pv,
        ..gk7
    };
    assert_eq!(gk7_pv.standard_epsg(), Some(28407));

    let Projection::Transverse { system: msk2, .. } =
        Projection::from_epsg(6336102).expect("MSK-61 zone 2")
    else {
        panic!("expected MSK-61 Transverse");
    };
    let msk2_pv = System {
        datum: pulkovo_pv,
        ..msk2
    };
    assert_eq!(msk2_pv.standard_epsg(), None);
    let wkt = msk2_pv.to_wkt1(None);
    assert!(
        wkt.contains("Pulkovo_1942"),
        "expected Pulkovo_1942 in {wkt}"
    );
    assert!(
        wkt.contains("Krassowsky 1940"),
        "expected Krassowsky 1940 in {wkt}"
    );
    assert!(
        wkt.contains("MSK-61 / Pulkovo 1942 zone 2"),
        "expected MSK-61 label in {wkt}"
    );
}

#[test]
fn geographic_affine_promotion_parity_wrapping_and_pole_clamping() {
    let wgs84 = CrsSpec::from_epsg(4326).expect("EPSG:4326");

    // 1. Direct pixel-affine and planar TieGrid both promote to GeographicAffine,
    //    while curvilinear >2x2 grids stay TieGrid -> DenseTieGrid.
    let affine_frame =
        Frame::from_crs_pixel_affine(&wgs84, [0.1, 0.0, -10.0, 0.0, -0.1, 50.0], 100, 100)
            .expect("valid geographic affine");
    assert!(affine_frame.is_geographic_affine());
    assert!(affine_frame.axial());

    let planar_ties = [
        Tie {
            fx: 0.0,
            fy: 0.0,
            lat: 50.0,
            lon: -10.0,
        },
        Tie {
            fx: 1.0,
            fy: 0.0,
            lat: 50.0,
            lon: 0.0,
        },
        Tie {
            fx: 0.0,
            fy: 1.0,
            lat: 40.0,
            lon: -10.0,
        },
        Tie {
            fx: 1.0,
            fy: 1.0,
            lat: 40.0,
            lon: 0.0,
        },
    ];
    let planar_grid = TieGrid::new(&planar_ties).expect("planar grid");
    let promoted = Frame::from_grid_with_crs(planar_grid.clone(), Some(&wgs84));
    assert!(promoted.is_geographic_affine());
    for (fx, fy) in [(0.0, 0.0), (0.25, 0.75), (0.5, 0.5), (1.0, 1.0)] {
        let (p_lat, p_lon) = promoted.geodetic(fx, fy);
        let (g_lat, g_lon) = planar_grid.geodetic(fx, fy);
        assert!((p_lat - g_lat).abs() < 1e-12);
        assert!((p_lon - g_lon).abs() < 1e-12);
    }

    // Nonlinear 3x3 TieGrid must remain TieGrid and export as DenseTieGrid.
    let mut curved_ties = Vec::new();
    for fy in [0.0, 0.5, 1.0] {
        for fx in [0.0, 0.5, 1.0] {
            curved_ties.push(Tie {
                fx,
                fy,
                lat: 40.0 - 5.0 * fy + 0.2 * fx * fx,
                lon: 10.0 + 5.0 * fx + 0.15 * fy * fy,
            });
        }
    }
    let curved_frame = Frame::from_grid_with_crs(
        TieGrid::new(&curved_ties).expect("curved grid"),
        Some(&wgs84),
    );
    assert!(!curved_frame.is_geographic_affine());
    assert!(matches!(
        curved_frame.export_georef(100, 100),
        FrameExportGeoref::DenseTieGrid { .. }
    ));

    // 2. Out-of-range latitude is rejected; pole-touching PixelIsPoint clamps cleanly.
    assert!(
        Frame::from_crs_pixel_affine(&wgs84, [1.0, 0.0, 0.0, 0.0, -1.0, 95.0], 10, 10).is_none()
    );
    let pole_point =
        Frame::from_crs_pixel_affine(&wgs84, [0.1, 0.0, -180.05, 0.0, -0.1, 90.05], 3601, 1801)
            .expect("pole-touching PixelIsPoint");
    assert!(pole_point.is_geographic_affine());
    assert_eq!(pole_point.geodetic(0.0, 0.0).0, 90.0);
    assert_eq!(pole_point.geodetic(1.0, 1.0).0, -90.0);
    assert!((pole_point.geodetic(0.5, 10.5 / 1801.0).0 - 89.0).abs() < 1e-12);

    // 3. Longitude wrapping: >170 deg (240 deg [-120, 120]), [0, 360], and antimeridian [170, 190].
    let wide = Frame::from_crs_pixel_affine(&wgs84, [1.0, 0.0, -120.0, 0.0, -1.0, 10.0], 240, 20)
        .expect("240 deg wide");
    assert!(wide.is_geographic_affine());
    let (fx_w, fy_w) = wide.fraction_at(0.0, -110.0).expect("west hit");
    assert!((fx_w - 10.0 / 240.0).abs() < 1e-12 && (fy_w - 0.5).abs() < 1e-12);
    let (fx_e, _) = wide.fraction_at(0.0, 110.0).expect("east hit");
    assert!((fx_e - 230.0 / 240.0).abs() < 1e-12);
    assert!(wide.fraction_at(0.0, 175.0).is_none(), "Pacific gap miss");

    let wrap_360 = Frame::from_crs_pixel_affine(&wgs84, [1.0, 0.0, 0.0, 0.0, -1.0, 10.0], 360, 20)
        .expect("[0, 360]");
    let (fx_270, _) = wrap_360.fraction_at(0.0, -90.0).expect("-90 -> 270");
    assert!((fx_270 - 0.75).abs() < 1e-12);
    let (fx_270_u, _) = wrap_360
        .fraction_at_unclamped(15.0, -90.0)
        .expect("unclamped [0, 360]");
    assert!((fx_270_u - 0.75).abs() < 1e-12);

    let antimeridian =
        Frame::from_crs_pixel_affine(&wgs84, [0.2, 0.0, 170.0, 0.0, -0.2, 10.0], 100, 100)
            .expect("antimeridian [170, 190]");
    let (fx_am, fy_am) = antimeridian
        .fraction_at(0.0, -175.0)
        .expect("-175 -> +185 inside [170, 190]");
    assert!((fx_am - 0.75).abs() < 1e-12 && (fy_am - 0.5).abs() < 1e-12);
    assert!(antimeridian.fraction_at(0.0, 0.0).is_none());
    let (fx_am_u, fy_am_u) = antimeridian
        .fraction_at_unclamped(12.0, -175.0)
        .expect("unclamped antimeridian");
    assert!((fx_am_u - 0.75).abs() < 1e-12 && (fy_am_u - (-0.1)).abs() < 1e-12);
}

#[test]
fn geographic_affine_pixel_affine_to_respects_datum_and_wrap_branch_guards() {
    use crate::geo::{Datum, HelmertConvention, KRASOVSKY};

    let wgs84 = CrsSpec::from_epsg(4326).expect("EPSG:4326");
    let pulkovo = CrsSpec::from_epsg(4284).expect("EPSG:4284");
    let step_10 = 10.0 / 3600.0;
    let step_20 = 20.0 / 3600.0;

    // Matching WGS84 across mixed resolutions (10 arcsec -> 20 arcsec).
    let src_wgs =
        Frame::from_crs_pixel_affine(&wgs84, [step_10, 0.0, 39.0, 0.0, -step_10, 48.0], 360, 360)
            .expect("10 arcsec WGS84");
    let dst_wgs =
        Frame::from_crs_pixel_affine(&wgs84, [step_20, 0.0, 39.0, 0.0, -step_20, 48.0], 180, 180)
            .expect("20 arcsec WGS84");
    let m = src_wgs
        .pixel_affine_to(360, 360, &dst_wgs, 180, 180)
        .expect("same WGS84 affine");
    let tx = m[0] * 10.5 + m[1] * 20.5 + m[2];
    let ty = m[3] * 10.5 + m[4] * 20.5 + m[5];
    assert!((tx - 5.25).abs() < 1e-12 && (ty - 10.25).abs() < 1e-12);

    // Pulkovo 1942 CoordinateFrame vs PositionVector matches in pixel_affine_to.
    let d_cf = Datum {
        ellipsoid: KRASOVSKY,
        shift_m: [23.57, -140.95, -79.8],
        rotate_sec: [0.0, -0.35, -0.79],
        scale_ppm: -0.22,
        convention: HelmertConvention::CoordinateFrame,
    };
    let d_pv = Datum::from_towgs84(KRASOVSKY, d_cf.to_towgs84());
    let crs_cf = CrsSpec::Geographic {
        datum: d_cf,
        epsg: Some(4284),
        label: "CF".to_string(),
        warning: None,
    };
    let crs_pv = CrsSpec::Geographic {
        datum: d_pv,
        epsg: Some(4284),
        label: "PV".to_string(),
        warning: None,
    };
    let f_cf =
        Frame::from_crs_pixel_affine(&crs_cf, [step_10, 0.0, 39.0, 0.0, -step_10, 48.0], 100, 100)
            .expect("CF frame");
    let f_pv =
        Frame::from_crs_pixel_affine(&crs_pv, [step_20, 0.0, 39.0, 0.0, -step_20, 48.0], 50, 50)
            .expect("PV frame");
    assert!(f_cf.pixel_affine_to(100, 100, &f_pv, 50, 50).is_some());

    // Matching GeographicProj (WKT-backed EPSG:4284) composes; mismatched datum returns None.
    let proj_crs = CrsSpec::from_wkt(
        r#"GEOGCS["Pulkovo 1942",DATUM["Pulkovo_1942",SPHEROID["Krassowsky 1940",6378245,298.3],TOWGS84[23.57,-140.95,-79.8,0,0.35,0.79,-0.22]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433]]"#,
    )
    .expect("geographic WKT");
    assert!(matches!(proj_crs, CrsSpec::GeographicProj(_)));
    let f_proj_a = Frame::from_crs_pixel_affine(
        &proj_crs,
        [step_10, 0.0, 39.0, 0.0, -step_10, 48.0],
        100,
        100,
    )
    .expect("GeographicProj A");
    let f_proj_b =
        Frame::from_crs_pixel_affine(&proj_crs, [step_20, 0.0, 39.0, 0.0, -step_20, 48.0], 50, 50)
            .expect("GeographicProj B");
    assert!(
        f_proj_a
            .pixel_affine_to(100, 100, &f_proj_b, 50, 50)
            .is_some()
    );

    let f_pulkovo = Frame::from_crs_pixel_affine(
        &pulkovo,
        [step_10, 0.0, 39.0, 0.0, -step_10, 48.0],
        100,
        100,
    )
    .expect("Pulkovo frame");
    assert!(
        src_wgs
            .pixel_affine_to(360, 360, &f_pulkovo, 100, 100)
            .is_none(),
        "mismatched datums must return None"
    );

    // Wrap-branch guards: [0, 360] vs [-180, 180], [170, 190] vs [-180, -170],
    // and [-180.05, 180.05] PixelIsPoint global vs [-180, 180] must return None.
    let f_0_360 = Frame::from_crs_pixel_affine(&wgs84, [1.0, 0.0, 0.0, 0.0, -1.0, 90.0], 360, 180)
        .expect("[0, 360]");
    let f_pm180 =
        Frame::from_crs_pixel_affine(&wgs84, [1.0, 0.0, -180.0, 0.0, -1.0, 90.0], 360, 180)
            .expect("[-180, 180]");
    assert!(f_0_360.fraction_affine_to(&f_pm180).is_none());

    let f_am_pos =
        Frame::from_crs_pixel_affine(&wgs84, [0.1, 0.0, 170.0, 0.0, -0.1, 10.0], 200, 100)
            .expect("[170, 190]");
    let f_am_neg =
        Frame::from_crs_pixel_affine(&wgs84, [0.1, 0.0, -180.0, 0.0, -0.1, 10.0], 100, 100)
            .expect("[-180, -170]");
    assert!(f_am_pos.fraction_affine_to(&f_am_neg).is_none());

    let f_pip_global =
        Frame::from_crs_pixel_affine(&wgs84, [0.1, 0.0, -180.05, 0.0, -0.1, 90.05], 3601, 1801)
            .expect("[-180.05, 180.05]");
    assert!(f_pip_global.fraction_affine_to(&f_pm180).is_none());

    // Two non-straddling [0, 360] frames ([200, 210] and [205, 215]) compose directly.
    let f_200 = Frame::from_crs_pixel_affine(&wgs84, [0.1, 0.0, 200.0, 0.0, -0.1, 10.0], 100, 100)
        .expect("[200, 210]");
    let f_205 = Frame::from_crs_pixel_affine(&wgs84, [0.1, 0.0, 205.0, 0.0, -0.1, 10.0], 100, 100)
        .expect("[205, 215]");
    let m_360 = f_200
        .pixel_affine_to(100, 100, &f_205, 100, 100)
        .expect("non-straddling [0, 360] pair");
    assert!((m_360[0] * 50.5 + m_360[1] * 10.5 + m_360[2] - 0.5).abs() < 1e-12);
}
