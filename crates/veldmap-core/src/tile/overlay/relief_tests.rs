use glam::DVec3;

use crate::geo::{CrsSpec, Frame, Projection, WGS84};

use super::{
    aspect_compass_label, build_relief_warp_patch, contravariant_tangents_at,
    sample_terrain_from_3x3, vertical_unit_to_metres,
};

fn build_synthetic_window(
    frame: &Frame,
    width: u32,
    height: u32,
    px: u32,
    py: u32,
    slope_deg: f64,
    aspect_deg: f64,
) -> [[Option<f64>; 3]; 3] {
    let w = f64::from(width);
    let h = f64::from(height);
    let (lat0, lon0) = frame.geodetic((f64::from(px) + 0.5) / w, (f64::from(py) + 0.5) / h);
    let (p0, normal) = WGS84.surface_ecef_and_normal(lat0, lon0);
    let east_raw = DVec3::new(-normal.y, normal.x, 0.0);
    let e_east = if east_raw.length_squared() > 1e-12 {
        east_raw.normalize()
    } else {
        DVec3::Y
    };
    let e_north = normal.cross(e_east).normalize();

    // Downslope unit vector points toward `aspect_deg` clockwise from North;
    // uphill gradient is opposite to downslope.
    let az = aspect_deg.to_radians();
    let downslope = e_east * az.sin() + e_north * az.cos();
    let uphill_grad = -downslope * slope_deg.to_radians().tan();

    let mut win = [[None; 3]; 3];
    for dy in -1_i32..=1 {
        for dx in -1_i32..=1 {
            let nx = f64::from(px as i32 + dx) + 0.5;
            let ny = f64::from(py as i32 + dy) + 0.5;
            let (lat, lon) = frame.geodetic(nx / w, ny / h);
            let (p, _) = WGS84.surface_ecef_and_normal(lat, lon);
            let disp = p - p0;
            let tangent_disp = disp - normal * disp.dot(normal);
            let elev = 500.0 + tangent_disp.dot(uphill_grad);
            win[(dy + 1) as usize][(dx + 1) as usize] = Some(elev);
        }
    }
    win
}

#[test]
fn analytic_slope_and_aspect_accurate_across_latitudes() {
    let crs = CrsSpec::from_epsg(4326).expect("EPSG:4326");
    for &lat in &[0.0_f64, 60.0, 80.0] {
        // Geographic EPSG:4326 raster (~30 m pixels at equator, narrower in lon at high lat).
        let deg_px = 1.0 / 3600.0;
        let width = 512_u32;
        let height = 512_u32;
        let frame = Frame::from_crs_pixel_affine(
            &crs,
            [
                deg_px,
                0.0,
                10.0,
                0.0,
                -deg_px,
                lat + deg_px * f64::from(height) * 0.5,
            ],
            width,
            height,
        )
        .expect("geographic frame");

        for &(target_slope, target_aspect) in &[(15.0, 0.0), (28.5, 135.0), (42.0, 260.0)] {
            let win = build_synthetic_window(
                &frame,
                width,
                height,
                256,
                256,
                target_slope,
                target_aspect,
            );
            let sample = sample_terrain_from_3x3(&frame, width, height, 256, 256, win, 1.0)
                .expect("valid sample");
            let slope = sample.slope_deg.expect("slope");
            let aspect = sample.aspect_deg.expect("aspect");
            let aspect_err = ((aspect - target_aspect + 540.0).rem_euclid(360.0) - 180.0).abs();
            assert!(
                (slope - target_slope).abs() < 0.02,
                "lat={lat}, target_slope={target_slope}, got={slope}"
            );
            assert!(
                aspect_err < 0.05,
                "lat={lat}, target_aspect={target_aspect}, got={aspect} (err={aspect_err})"
            );
        }
    }
}

#[test]
fn cm_scale_drone_dsm_does_not_trip_degeneracy_guard() {
    // 0.01 m/px (1 cm GSD) UTM Zone 37N drone DSM: g00 = g11 = 1e-4, det = 1e-8.
    let utm37 = Projection::from_epsg(32637).expect("UTM 37N");
    let width = 1024_u32;
    let height = 1024_u32;
    let frame = Frame::from_pixel_affine(
        utm37,
        [0.01, 0.0, 410_000.0, 0.0, -0.01, 6_180_000.0],
        width,
        height,
    )
    .expect("cm-scale UTM frame");

    let (tx, ty) = contravariant_tangents_at(&frame, width, height, 512.5, 512.5);
    assert!(
        (tx.length() - 100.0).abs() < 0.5,
        "1 cm GSD must yield ~100 px/m contravariant tangent, got {}",
        tx.length()
    );
    assert!(
        (ty.length() - 100.0).abs() < 0.5,
        "1 cm GSD must yield ~100 px/m contravariant tangent, got {}",
        ty.length()
    );

    let win = build_synthetic_window(&frame, width, height, 512, 512, 33.0, 215.0);
    let sample =
        sample_terrain_from_3x3(&frame, width, height, 512, 512, win, 1.0).expect("sample");
    let slope = sample.slope_deg.expect("cm-scale slope");
    let aspect = sample.aspect_deg.expect("cm-scale aspect");
    let aspect_err = ((aspect - 215.0 + 540.0).rem_euclid(360.0) - 180.0).abs();
    assert!(
        (slope - 33.0).abs() < 0.05,
        "cm-scale slope expected 33.0, got {slope}"
    );
    assert!(
        aspect_err < 0.1,
        "cm-scale aspect expected 215.0, got {aspect}"
    );
}

#[test]
fn rotated_and_mirrored_projected_dem_preserves_slope_and_aspect() {
    let utm33 = Projection::from_epsg(32633).expect("UTM 33N");
    let width = 512_u32;
    let height = 512_u32;
    let theta = 37.0_f64.to_radians();
    let gsd = 5.0;
    // Rotated + south-up (mirrored) affine: x = a0*i + a1*j + a2, y = a3*i + a4*j + a5.
    let frame = Frame::from_pixel_affine(
        utm33,
        [
            gsd * theta.cos(),
            -gsd * theta.sin(),
            500_000.0,
            gsd * theta.sin(),
            gsd * theta.cos(),
            5_200_000.0,
        ],
        width,
        height,
    )
    .expect("rotated UTM frame");

    let win = build_synthetic_window(&frame, width, height, 256, 256, 22.5, 310.0);
    let sample =
        sample_terrain_from_3x3(&frame, width, height, 256, 256, win, 1.0).expect("sample");
    let slope = sample.slope_deg.expect("rotated slope");
    let aspect = sample.aspect_deg.expect("rotated aspect");
    let aspect_err = ((aspect - 310.0 + 540.0).rem_euclid(360.0) - 180.0).abs();
    assert!(
        (slope - 22.5).abs() < 0.05,
        "rotated slope expected 22.5, got {slope}"
    );
    assert!(
        aspect_err < 0.1,
        "rotated aspect expected 310.0, got {aspect}"
    );
}

#[test]
fn polar_stereographic_is_smooth_while_geographic_pole_clamps_safely() {
    // Smooth WGS84 / UPS North (EPSG:32661) across the exact North Pole (lat = +90).
    let ups = Projection::from_epsg(32661).expect("UPS North");
    let width = 256_u32;
    let height = 256_u32;
    let gsd = 100.0;
    let frame_ups = Frame::from_pixel_affine(
        ups,
        [
            gsd,
            0.0,
            2_000_000.0 - gsd * 128.0,
            0.0,
            -gsd,
            2_000_000.0 + gsd * 128.0,
        ],
        width,
        height,
    )
    .expect("UPS North frame");

    let (tx, ty) = contravariant_tangents_at(&frame_ups, width, height, 128.0, 128.0);
    assert!(tx.is_finite() && ty.is_finite());
    assert!(
        (tx.length() - 1.0 / gsd).abs() < 2e-4 && (ty.length() - 1.0 / gsd).abs() < 2e-4,
        "UPS tangents at exact pole should stay smooth (~0.01 px/m), got {}, {}",
        tx.length(),
        ty.length()
    );

    // Geographic EPSG:4326 touching exact lat = +90 deg: longitude metric collapses (g00 -> 0).
    let crs4326 = CrsSpec::from_epsg(4326).expect("EPSG:4326");
    let frame_geo =
        Frame::from_crs_pixel_affine(&crs4326, [0.01, 0.0, 0.0, 0.0, -0.01, 90.0], 256, 256)
            .expect("polar geographic frame");
    let (tx_pole, ty_pole) = contravariant_tangents_at(&frame_geo, 256, 256, 128.0, 0.0);
    assert_eq!(tx_pole, DVec3::ZERO);
    assert_eq!(ty_pole, DVec3::ZERO);
}

#[test]
fn nodata_neighbors_fall_back_to_one_sided_and_isolated_pixel_omits_slope() {
    let utm37 = Projection::from_epsg(32637).expect("UTM 37N");
    let frame = Frame::from_pixel_affine(
        utm37,
        [10.0, 0.0, 400_000.0, 0.0, -10.0, 6_000_000.0],
        64,
        64,
    )
    .expect("UTM frame");

    // Pure Eastward rise of 10 m per 10 m pixel -> 45 deg slope facing West (270 deg).
    let mut win = [
        [Some(0.0), Some(10.0), Some(20.0)],
        [Some(0.0), Some(10.0), Some(20.0)],
        [Some(0.0), Some(10.0), Some(20.0)],
    ];
    // Mask left column (simulating NoData override or raster left edge).
    win[0][0] = None;
    win[1][0] = None;
    win[2][0] = None;

    let sample = sample_terrain_from_3x3(&frame, 64, 64, 0, 32, win, 1.0).expect("sample");
    assert_eq!(sample.elevation, 10.0);
    assert!(
        (sample.slope_deg.expect("one-sided slope") - 45.0).abs() < 0.1,
        "got {:?}",
        sample.slope_deg
    );
    let aspect = sample.aspect_deg.expect("one-sided aspect");
    assert!(
        (aspect - 270.0).abs() < 2.0,
        "expected West (~270 deg), got {aspect}"
    );
    assert_eq!(aspect_compass_label(aspect), "W");

    // Completely isolated center pixel surrounded by NoData.
    let isolated = [
        [None, None, None],
        [None, Some(123.4), None],
        [None, None, None],
    ];
    let iso_sample =
        sample_terrain_from_3x3(&frame, 64, 64, 32, 32, isolated, 1.0).expect("isolated");
    assert_eq!(iso_sample.elevation, 123.4);
    assert_eq!(iso_sample.slope_deg, None);
    assert_eq!(iso_sample.aspect_deg, None);
}

#[test]
fn build_relief_warp_patch_produces_finite_tangents_for_clipped_cells() {
    let crs4326 = CrsSpec::from_epsg(4326).expect("EPSG:4326");
    let frame =
        Frame::from_crs_pixel_affine(&crs4326, [0.001, 0.0, 10.0, 0.0, -0.001, 50.0], 700, 600)
            .expect("geographic frame");
    let patch = build_relief_warp_patch(&frame, 700, 600, [512.0, 512.0, 700.0, 600.0], 16);
    let expected = 17 * 17;
    assert_eq!(patch.warp.rel_positions.len(), expected);
    assert_eq!(patch.tangent_x.len(), expected);
    assert_eq!(patch.tangent_y.len(), expected);
    assert!(
        patch
            .tangent_x
            .iter()
            .chain(&patch.tangent_y)
            .all(|v| v.iter().all(|c| c.is_finite()))
    );
    assert!(patch.tangent_x[0].iter().any(|&c| c.abs() > 0.0));
}

#[test]
fn flat_terrain_and_near_north_aspect_wrap_stay_within_range() {
    let crs = CrsSpec::from_epsg(4326).expect("EPSG:4326");
    let frame = Frame::from_crs_pixel_affine(
        &crs,
        [1.0 / 3600.0, 0.0, 10.0, 0.0, -1.0 / 3600.0, 45.0],
        64,
        64,
    )
    .expect("geographic frame");

    let flat = [[Some(250.0); 3]; 3];
    let flat_sample = sample_terrain_from_3x3(&frame, 64, 64, 32, 32, flat, 1.0).expect("flat");
    assert_eq!(flat_sample.slope_deg, Some(0.0));
    assert_eq!(flat_sample.aspect_deg, None);

    // Downslope almost due North with a tiny negative East component so
    // `rem_euclid(360.0)` would round to `360.0` without an explicit wrap guard.
    let mut near_north = [
        [Some(0.0), Some(0.0), Some(0.0)],
        [Some(10.0), Some(10.0), Some(10.0)],
        [Some(20.0), Some(20.0), Some(20.0)],
    ];
    near_north[1][2] = Some(10.0 + 1e-16);
    let north_sample =
        sample_terrain_from_3x3(&frame, 64, 64, 32, 32, near_north, 1.0).expect("near north");
    let aspect = north_sample.aspect_deg.expect("north aspect");
    assert!(
        (0.0..360.0).contains(&aspect),
        "aspect must stay strictly in [0, 360), got {aspect}"
    );
}

#[test]
fn coarse_polar_stereographic_pole_straddling_stencil_uses_ecef_chord() {
    // 40 km pixels centered near the North Pole (UPS North, EPSG:32661) so
    // a pixel 15 km south of the pole has `|lat0| ~ 89.86 deg` (<= 89.9 deg)
    // while its ±0.5 px stencil crosses the pole.
    let ups = Projection::from_epsg(32661).expect("UPS North");
    let px_m = 40_000.0;
    let frame = Frame::from_pixel_affine(
        ups,
        [
            px_m,
            0.0,
            2_000_000.0 - 8.0 * px_m,
            0.0,
            -px_m,
            2_000_000.0 + 8.0 * px_m,
        ],
        16,
        16,
    )
    .expect("coarse UPS frame");
    let (tx, ty) = contravariant_tangents_at(&frame, 16, 16, 8.0, 8.375);
    assert!(
        (tx.length() - 1.0 / px_m).abs() < 1e-6,
        "expected ~{}, got {}",
        1.0 / px_m,
        tx.length()
    );
    assert!(
        (ty.length() - 1.0 / px_m).abs() < 1e-6,
        "expected ~{}, got {}",
        1.0 / px_m,
        ty.length()
    );
}

#[test]
fn vertical_unit_to_metres_normalizes_feet_and_metric_units_for_slope() {
    assert_eq!(vertical_unit_to_metres("m"), Some(1.0));
    assert_eq!(vertical_unit_to_metres("METRES"), Some(1.0));
    assert_eq!(vertical_unit_to_metres("ft"), Some(0.3048));
    assert_eq!(vertical_unit_to_metres("Linear_Foot"), Some(0.3048));
    assert!((vertical_unit_to_metres("US ft").expect("us ft") - 1200.0 / 3937.0).abs() < 1e-12);
    assert!((vertical_unit_to_metres("foot_us").expect("foot_us") - 1200.0 / 3937.0).abs() < 1e-12);
    assert_eq!(vertical_unit_to_metres("Linear_Kilometre"), Some(1000.0));
    assert_eq!(vertical_unit_to_metres("km"), Some(1000.0));
    assert_eq!(vertical_unit_to_metres("cm"), Some(0.01));
    assert_eq!(vertical_unit_to_metres("unknown"), None);

    // 10 m/px UTM grid with a 10 m/px rise (= 45 deg slope), stored in international feet
    // (10 / 0.3048 ft per pixel).
    let utm = Projection::from_epsg(32637).expect("UTM 37N");
    let frame =
        Frame::from_pixel_affine(utm, [10.0, 0.0, 500_000.0, 0.0, -10.0, 4_500_000.0], 64, 64)
            .expect("utm frame");
    let step_ft = 10.0 / 0.3048;
    let win_ft = [
        [Some(0.0), Some(step_ft), Some(2.0 * step_ft)],
        [Some(0.0), Some(step_ft), Some(2.0 * step_ft)],
        [Some(0.0), Some(step_ft), Some(2.0 * step_ft)],
    ];
    let sample =
        sample_terrain_from_3x3(&frame, 64, 64, 32, 32, win_ft, 0.3048).expect("scaled sample");
    // Elevation remains in native source units (ft), while slope normalizes to ~45 deg.
    assert!((sample.elevation - step_ft).abs() < 1e-9);
    let slope = sample.slope_deg.expect("slope");
    assert!(
        (slope - 45.0).abs() < 0.05,
        "expected ~45 deg slope after ft->m normalization, got {slope}"
    );
}

#[test]
fn build_relief_warp_patch_matches_contravariant_tangents_across_frame_kinds_and_poles() {
    use crate::geo::{Tie, TieGrid};

    let assert_patch_parity = |frame: &Frame,
                               width: u32,
                               height: u32,
                               cell: [f64; 4],
                               segments: u32,
                               rel_tol: f64,
                               label: &str| {
        let patch = build_relief_warp_patch(frame, width, height, cell, segments);
        let side = (segments + 1) as usize;
        assert_eq!(patch.tangent_x.len(), side * side);
        assert_eq!(patch.tangent_y.len(), side * side);
        let denom = f64::from(segments);
        let along = |from: f64, to: f64, step: usize| {
            if step == 0 {
                from
            } else if step + 1 == side {
                to
            } else {
                from + (to - from) * (step as f64 / denom)
            }
        };
        for row in 0..side {
            let y = along(cell[1], cell[3], row);
            for col in 0..side {
                let x = along(cell[0], cell[2], col);
                let idx = row * side + col;
                let (exp_x, exp_y) = contravariant_tangents_at(frame, width, height, x, y);
                let got_x = glam::Vec3::from_array(patch.tangent_x[idx]).as_dvec3();
                let got_y = glam::Vec3::from_array(patch.tangent_y[idx]).as_dvec3();
                let tol_x = exp_x.length() * rel_tol + 1e-9;
                let tol_y = exp_y.length() * rel_tol + 1e-9;
                assert!(
                    (got_x - exp_x).length() <= tol_x && (got_y - exp_y).length() <= tol_y,
                    "{label} mismatch at ({row}, {col}): got=({got_x:?}, {got_y:?}), exp=({exp_x:?}, {exp_y:?})"
                );
            }
        }
    };

    // 1. COP-DEM EPSG:4326 PixelIsPoint regional patch (analytical GeographicAffine fast path).
    let crs4326 = CrsSpec::from_epsg(4326).expect("EPSG:4326");
    let step = 1.0 / 3600.0;
    let cop_dem = Frame::from_crs_pixel_affine(
        &crs4326,
        [step, 0.0, 39.0 - 0.5 * step, 0.0, -step, 48.0 + 0.5 * step],
        3601,
        3601,
    )
    .expect("COP-DEM frame");
    assert_patch_parity(
        &cop_dem,
        3601,
        3601,
        [0.0, 0.0, 512.0, 512.0],
        16,
        1e-5,
        "cop_dem",
    );

    // 2. Polar & wide-longitude GeographicAffine (>80° & >30° + crossing 89.9° ECEF fallback).
    let polar_geo = Frame::from_crs_pixel_affine(&crs4326, [40.0, 0.0, 0.0, 0.0, -2.0, 90.0], 8, 8)
        .expect("polar wide-lon geographic");
    assert_patch_parity(
        &polar_geo,
        8,
        8,
        [0.0, 0.0, 8.0, 8.0],
        8,
        1e-5,
        "polar_geo_ecef_fallback",
    );

    // 3. Axial WebMercator frame (analytical WebMercator fast path).
    let wm = Projection::WebMercator;
    let (wx0, wy1) = wm.from_geodetic(52.0, 35.0);
    let (wx1, wy0) = wm.from_geodetic(50.0, 37.0);
    let wm_frame = Frame::from_pixel_affine(
        wm,
        [(wx1 - wx0) / 512.0, 0.0, wx0, 0.0, (wy0 - wy1) / 512.0, wy1],
        512,
        512,
    )
    .expect("WebMercator frame");
    assert_patch_parity(
        &wm_frame,
        512,
        512,
        [0.0, 0.0, 512.0, 512.0],
        16,
        1e-4,
        "web_mercator",
    );

    // 4. Non-axial rotated UTM frame (reuses center geodetic, 6 -> 5 calls/vertex).
    let utm37 = Projection::from_epsg(32637).expect("UTM 37N");
    let theta = 25.0_f64.to_radians();
    let gsd = 10.0;
    let rot_utm = Frame::from_pixel_affine(
        utm37,
        [
            gsd * theta.cos(),
            -gsd * theta.sin(),
            500_000.0,
            gsd * theta.sin(),
            gsd * theta.cos(),
            5_500_000.0,
        ],
        256,
        256,
    )
    .expect("rotated UTM frame");
    assert_patch_parity(
        &rot_utm,
        256,
        256,
        [0.0, 0.0, 256.0, 256.0],
        16,
        1e-5,
        "rotated_utm",
    );

    // 5. Axial nonlinear TieGrid (O(side) 1D stencil path) and non-axial nonlinear TieGrid.
    let mut axial_ties = Vec::new();
    for (iy, lat) in [50.0, 48.0, 45.0].iter().enumerate() {
        let fy = iy as f64 * 0.5;
        for (ix, lon) in [10.0, 12.0, 15.0].iter().enumerate() {
            let fx = ix as f64 * 0.5;
            axial_ties.push(Tie {
                fx,
                fy,
                lat: *lat,
                lon: *lon,
            });
        }
    }
    let axial_tie_frame = Frame::from_grid_with_crs(
        TieGrid::new(&axial_ties).expect("axial nonlinear grid"),
        Some(&crs4326),
    );
    assert!(axial_tie_frame.axial());
    assert_patch_parity(
        &axial_tie_frame,
        256,
        256,
        [0.0, 0.0, 256.0, 256.0],
        8,
        1e-5,
        "axial_tie_grid",
    );

    let mut curved_ties = Vec::new();
    for fy in [0.0, 0.5, 1.0] {
        for fx in [0.0, 0.5, 1.0] {
            curved_ties.push(Tie {
                fx,
                fy,
                lat: 45.0 - 4.0 * fy + 0.3 * fx * fx,
                lon: 12.0 + 4.0 * fx + 0.25 * fy * fy,
            });
        }
    }
    let curved_frame = Frame::from_grid_with_crs(
        TieGrid::new(&curved_ties).expect("non-axial curved grid"),
        Some(&crs4326),
    );
    assert!(!curved_frame.axial());
    assert_patch_parity(
        &curved_frame,
        256,
        256,
        [0.0, 0.0, 256.0, 256.0],
        8,
        1e-5,
        "non_axial_tie_grid",
    );
}
