use super::super::viewport_geo::minimal_circular_bbox;
use super::*;

#[test]
fn zoom_steps_prefers_active_pinch_over_residual_scroll() {
    assert!((zoom_steps_from_input(48.0, 1.0) - 1.0).abs() < 1e-12);
    assert!((zoom_steps_from_input(-24.0, 1.0) + 0.5).abs() < 1e-12);
    let pinch = zoom_steps_from_input(96.0, ZOOM_PER_CLICK as f32);
    assert!((pinch - 1.0).abs() < 1e-6, "pinch={pinch}");
    assert_eq!(zoom_steps_from_input(f32::NAN, 1.0), 0.0);
    assert_eq!(zoom_steps_from_input(0.0, f32::NAN), 0.0);
}

#[test]
fn circular_bbox_and_aoi_drag_handle_wide_views_and_antimeridian() {
    // Wide non-antimeridian view (-95..+95 = 190 deg) must stay [-95, +95],
    // never collapsing to a 10 deg patch.
    let wide = minimal_circular_bbox(&[
        (-20.0, -95.0),
        (-20.0, -30.0),
        (0.0, 0.0),
        (20.0, 30.0),
        (20.0, 95.0),
    ])
    .expect("wide");
    assert_eq!(wide, [-95.0, -20.0, 95.0, 20.0]);

    // True antimeridian crossing (+170..-170 = 20 deg span across 180).
    let pac =
        minimal_circular_bbox(&[(-10.0, 170.0), (0.0, 178.0), (10.0, -172.0), (10.0, -170.0)])
            .expect("antimeridian");
    assert_eq!(pac, [170.0, -10.0, -170.0, 10.0]);

    // Antimeridian drag eastbound and westbound.
    assert_eq!(
        aoi_drag_bbox((-5.0, 175.0), (5.0, -175.0)),
        Some([175.0, -5.0, -175.0, 5.0])
    );
    assert_eq!(
        aoi_drag_bbox((5.0, -175.0), (-5.0, 175.0)),
        Some([175.0, -5.0, -175.0, 5.0])
    );
}

#[test]
fn viewport_bbox_traces_earth_limb_and_visible_pole() {
    let vp = ViewportInteraction::default();

    // Earth-scale equatorial view: limb tracing must span close to the full
    // visible hemisphere (not collapse to an inset 5x5 core).
    let eq_cam = Camera::at(0.0, 20.0, 12_000_000.0);
    let eq_bbox = vp.viewport_bbox(&eq_cam).expect("equatorial globe bbox");
    assert!(
        (eq_bbox[3] - eq_bbox[1]) > 100.0,
        "expected wide latitude span on full-globe view, got {eq_bbox:?}"
    );
    assert!(
        (eq_bbox[2] - eq_bbox[0]) > 100.0,
        "expected wide longitude span on full-globe view, got {eq_bbox:?}"
    );

    // High-latitude globe view where North Pole is visible inside viewport:
    // must span full [-180, 180] longitude and reach +90.0 deg latitude.
    let pole_cam = Camera::at(80.0, 60.0, 5_000_000.0);
    let pole_bbox = vp.viewport_bbox(&pole_cam).expect("polar globe bbox");
    assert_eq!(pole_bbox[0], -180.0);
    assert_eq!(pole_bbox[2], 180.0);
    assert_eq!(pole_bbox[3], 90.0);

    // Rotated mid-latitude globe view with visible North Pole.
    let mut rot_cam = Camera::at(48.84, 65.66, 7_404_000.0);
    rot_cam.rotate_heading((-78.8_f64).to_radians());
    let rot_bbox = vp
        .viewport_bbox(&rot_cam)
        .expect("rotated polar globe bbox");
    assert_eq!(rot_bbox[0], -180.0);
    assert_eq!(rot_bbox[2], 180.0);
    assert_eq!(rot_bbox[3], 90.0);

    // Pole sitting between 0.98 and 1.0 NDC must still be detected cleanly
    // (matching the [0.0, 1.0] radial probe range).
    let edge_pole_cam = Camera::at(49.2, 65.7, 7_404_000.0);
    let edge_bbox = vp.viewport_bbox(&edge_pole_cam).expect("edge pole bbox");
    assert_eq!(edge_bbox[0], -180.0);
    assert_eq!(edge_bbox[2], 180.0);
    assert_eq!(edge_bbox[3], 90.0);

    // Zoomed-in directly over the North Pole (5 km altitude): must NEVER
    // invert south > north when all probes are above 89.9°.
    let over_north_cam = Camera::at(90.0, 0.0, 5_000.0);
    let over_north_bbox = vp.viewport_bbox(&over_north_cam).expect("over-pole bbox");
    assert_eq!(over_north_bbox[0], -180.0);
    assert_eq!(over_north_bbox[2], 180.0);
    assert_eq!(over_north_bbox[3], 90.0);
    assert!(
        over_north_bbox[1] > 89.9 && over_north_bbox[1] < over_north_bbox[3],
        "expected non-inverted tight polar cap, got {over_north_bbox:?}"
    );

    // South Pole visible: full longitude and south == -90.0.
    let south_cam = Camera::at(-85.0, -30.0, 3_000_000.0);
    let south_bbox = vp.viewport_bbox(&south_cam).expect("south pole bbox");
    assert_eq!(south_bbox[0], -180.0);
    assert_eq!(south_bbox[2], 180.0);
    assert_eq!(south_bbox[1], -90.0);
    assert!(south_bbox[3] > south_bbox[1]);

    // Deep orbit (80,000 km): 18-step limb bisection reaches close to true
    // ~85.8° horizon angular radius (not falling >6° short).
    let deep_cam = Camera::at(0.0, 0.0, 80_000_000.0);
    let deep_bbox = vp.viewport_bbox(&deep_cam).expect("deep orbit bbox");
    assert!(
        (deep_bbox[3] - deep_bbox[1]) > 165.0,
        "expected deep-orbit limb span > 165°, got {deep_bbox:?}"
    );

    // Extreme close zoom (2 m altitude) stays valid and finite.
    let close_cam = Camera::at(46.0, 7.7, 2.0);
    let close_bbox = vp.viewport_bbox(&close_cam).expect("2m zoom bbox");
    assert!(close_bbox.iter().all(|v| v.is_finite()));
    assert!((close_bbox[3] - close_bbox[1]) > 0.0 && (close_bbox[3] - close_bbox[1]) < 0.01);
}
