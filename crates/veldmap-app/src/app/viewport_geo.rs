//! Pure spherical and camera-projection bounding-box helpers (antimeridian-safe
//! circular bounding boxes, AOI drag boxes, horizon-limb ray bisection, and
//! visible-pole detection).

use veldmap_core::geo::{Camera, WGS84};
use veldmap_core::glam::DVec4;

/// Compute the minimal RFC 7946 `[west, south, east, north]` bounding box
/// covering `points` (supporting both wide hemispheric extents and antimeridian
/// crossings where `west > east` via the largest circular longitude gap).
pub(super) fn minimal_circular_bbox(points: &[(f64, f64)]) -> Option<[f64; 4]> {
    if points.len() < 2 {
        return None;
    }
    let mut min_lat = f64::INFINITY;
    let mut max_lat = f64::NEG_INFINITY;
    let mut lons = Vec::with_capacity(points.len());
    for &(lat, lon) in points {
        if !lat.is_finite() || !lon.is_finite() {
            continue;
        }
        min_lat = min_lat.min(lat);
        max_lat = max_lat.max(lat);
        lons.push(lon);
    }
    if lons.len() < 2 || (max_lat - min_lat) < 1e-6 {
        return None;
    }
    lons.sort_by(f64::total_cmp);

    let mut max_gap = (lons[0] + 360.0) - lons[lons.len() - 1];
    let mut gap_after_idx: Option<usize> = None;
    for i in 0..lons.len() - 1 {
        let gap = lons[i + 1] - lons[i];
        if gap > max_gap {
            max_gap = gap;
            gap_after_idx = Some(i);
        }
    }
    let lon_span = 360.0 - max_gap;
    if lon_span < 1e-6 {
        return None;
    }
    let (west, east) = match gap_after_idx {
        None => (lons[0], lons[lons.len() - 1]),
        Some(k) => (lons[k + 1], lons[k]),
    };
    Some([west, min_lat, east, max_lat])
}

/// Compute an RFC 7946 `[west, south, east, north]` drag rectangle between two
/// globe points using the shortest longitude arc (handling ±180° crossings).
pub(super) fn aoi_drag_bbox(start: (f64, f64), end: (f64, f64)) -> Option<[f64; 4]> {
    let (start_lat, start_lon) = start;
    let (end_lat, end_lon) = end;
    let dlon = (end_lon - start_lon + 540.0).rem_euclid(360.0) - 180.0;
    let south = start_lat.min(end_lat);
    let north = start_lat.max(end_lat);
    if dlon.abs() <= 1e-4 || (north - south) <= 1e-4 {
        return None;
    }
    let (west, east) = if dlon >= 0.0 {
        (start_lon, end_lon)
    } else {
        (end_lon, start_lon)
    };
    Some([west, south, east, north])
}

/// Binary-search along the normalized screen ray from `(0.5, 0.5)` toward an
/// off-globe point `(tx, ty)` to locate the visible horizon limb point.
fn probe_horizon_limb(camera: &Camera, aspect: f64, tx: f64, ty: f64) -> Option<(f64, f64)> {
    let mut lo = 0.0_f64;
    let mut hi = 1.0_f64;
    let mut best: Option<(f64, f64)> = None;
    for _ in 0..18 {
        let mid = 0.5 * (lo + hi);
        let nx = 0.5 + (tx - 0.5) * mid;
        let ny = 0.5 + (ty - 0.5) * mid;
        if let Some(pt) = camera.probe(nx, ny, aspect) {
            lo = mid;
            best = Some(pt);
        } else {
            hi = mid;
        }
    }
    best
}

/// Return whether a geographic pole (`+90` or `-90`) is both above the
/// ellipsoid horizon and projected inside the visible viewport.
fn is_pole_visible(camera: &Camera, aspect: f64, lat_deg: f64) -> bool {
    let (pole_ecef, normal) = WGS84.surface_ecef_and_normal(lat_deg, 0.0);
    let rel = pole_ecef - camera.eye_ecef();
    if normal.dot(-rel) <= 0.0 {
        return false;
    }
    let vp = camera.view_projection(aspect);
    let clip = vp * DVec4::new(rel.x, rel.y, rel.z, 1.0);
    if !clip.w.is_finite() || clip.w <= 0.0 {
        return false;
    }
    let ndc_x = clip.x / clip.w;
    let ndc_y = clip.y / clip.w;
    ndc_x.is_finite() && ndc_y.is_finite() && ndc_x.abs() <= 1.0 && ndc_y.abs() <= 1.0
}

/// Compute `[west, south, east, north]` covering the current visible globe
/// viewport by probing a 9×9 screen grid, tracing off-globe rays back to
/// the visible horizon limb, and handling visible poles cleanly.
pub(super) fn compute_viewport_bbox(camera: &Camera, aspect: f64) -> Option<[f64; 4]> {
    let mut hits = Vec::with_capacity(97);
    let mut any_missed = false;
    const GRID_STEPS: u32 = 8;
    for gy in 0..=GRID_STEPS {
        let ny = 0.02 + 0.96 * (f64::from(gy) / f64::from(GRID_STEPS));
        for gx in 0..=GRID_STEPS {
            let nx = 0.02 + 0.96 * (f64::from(gx) / f64::from(GRID_STEPS));
            if let Some(pt) = camera.probe(nx, ny, aspect) {
                hits.push(pt);
            } else {
                any_missed = true;
                // Only trace outer perimeter misses back to the limb to
                // capture the visible globe edge without redundant searches.
                if (gx == 0 || gx == GRID_STEPS || gy == 0 || gy == GRID_STEPS)
                    && let Some(limb_pt) = probe_horizon_limb(camera, aspect, nx, ny)
                {
                    hits.push(limb_pt);
                }
            }
        }
    }
    if any_missed {
        // Also sample 16 evenly spaced radial directions around screen
        // center so a circular Earth limb is captured evenly at all headings.
        for k in 0..16u32 {
            let angle = f64::from(k) * (std::f64::consts::TAU / 16.0);
            let tx = 0.5 + 0.5 * angle.cos();
            let ty = 0.5 + 0.5 * angle.sin();
            if let Some(pt) = camera
                .probe(tx, ty, aspect)
                .or_else(|| probe_horizon_limb(camera, aspect, tx, ty))
            {
                hits.push(pt);
            }
        }
    }
    let mut bbox = minimal_circular_bbox(&hits)?;
    let north_visible = is_pole_visible(camera, aspect, 90.0);
    let south_visible = is_pole_visible(camera, aspect, -90.0);
    if north_visible || south_visible {
        bbox[0] = -180.0;
        bbox[2] = 180.0;
        if north_visible {
            bbox[3] = 90.0;
        }
        if south_visible {
            bbox[1] = -90.0;
        }
    }
    Some(bbox)
}
