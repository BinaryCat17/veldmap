//! ESRI Shapefile planar CW-outer / CCW-hole ring-containment assignment for
//! `Polygon` and `MultiPolygon` records.
//!
//! Performed in the shapefile's native 2D CRS plane before reprojecting to
//! WGS84 so ring winding and nested island-in-hole containment are exact.

use veldmap_core::geo::{
    CrsSpec, GeoJsonGeometry, GeoPoint, Polygon, Ring, planar_ring_signed_area_units2,
};

use super::ShapefileError;

/// Clean a raw 2D planar ring: drop non-finite points, consecutive duplicates,
/// and duplicate closing vertex.
fn clean_planar_ring(raw: &[(f64, f64)]) -> Vec<(f64, f64)> {
    const EPS: f64 = 1e-12;
    let mut out: Vec<(f64, f64)> = Vec::with_capacity(raw.len());
    for &(x, y) in raw {
        if !(x.is_finite() && y.is_finite()) {
            continue;
        }
        if out
            .last()
            .is_none_or(|&(px, py)| (px - x).abs() > EPS || (py - y).abs() > EPS)
        {
            out.push((x, y));
        }
    }
    if out.len() > 1
        && let (Some(&(fx, fy)), Some(&(lx, ly))) = (out.first(), out.last())
        && (fx - lx).abs() <= EPS
        && (fy - ly).abs() <= EPS
    {
        out.pop();
    }
    out
}

/// Axis-aligned 2D bounding box `[min_x, min_y, max_x, max_y]`.
fn planar_bbox(ring: &[(f64, f64)]) -> [f64; 4] {
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for &(x, y) in ring {
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    }
    [min_x, min_y, max_x, max_y]
}

/// 2D ray-casting point-in-polygon test in planar source CRS coordinates.
fn point_in_planar_ring(ring: &[(f64, f64)], pt: (f64, f64)) -> bool {
    let n = ring.len();
    if n < 3 {
        return false;
    }
    let (px, py) = pt;
    let mut inside = false;
    for i in 0..n {
        let (ax, ay) = ring[i];
        let (bx, by) = ring[(i + 1) % n];
        if (ay <= py && by > py) || (by <= py && ay > py) {
            let x_cross = ax + (py - ay) * (bx - ax) / (by - ay);
            if px < x_cross {
                inside = !inside;
            }
        }
    }
    inside
}

/// Return `true` when `pt` lies within `eps` of any edge segment of `ring`.
fn point_on_ring_boundary(ring: &[(f64, f64)], pt: (f64, f64), eps: f64) -> bool {
    let n = ring.len();
    if n < 2 {
        return false;
    }
    let eps_sq = eps * eps;
    let (px, py) = pt;
    for i in 0..n {
        let (ax, ay) = ring[i];
        let (bx, by) = ring[(i + 1) % n];
        let dx = bx - ax;
        let dy = by - ay;
        let len_sq = dx * dx + dy * dy;
        let dist_sq = if len_sq <= eps_sq {
            let ex = px - ax;
            let ey = py - ay;
            ex * ex + ey * ey
        } else {
            let t = (((px - ax) * dx + (py - ay) * dy) / len_sq).clamp(0.0, 1.0);
            let qx = ax + t * dx;
            let qy = ay + t * dy;
            let ex = px - qx;
            let ey = py - qy;
            ex * ex + ey * ey
        };
        if dist_sq <= eps_sq {
            return true;
        }
    }
    false
}

/// Test whether `inner` is contained inside `outer` in the native 2D CRS plane.
///
/// Rejects immediately when `inner_bbox` extends outside `outer_bbox`, then
/// probes strictly non-boundary vertices (and edge midpoints when all vertices
/// touch `outer`'s boundary) so a hole touching a shared edge with an adjacent
/// outer ring is never misassigned.
fn ring_contains_ring(
    outer: &[(f64, f64)],
    outer_bbox: [f64; 4],
    inner: &[(f64, f64)],
    inner_bbox: [f64; 4],
) -> bool {
    if inner.is_empty() {
        return false;
    }
    let coord_scale = outer_bbox
        .iter()
        .copied()
        .map(f64::abs)
        .fold(0.0_f64, f64::max);
    let span = (outer_bbox[2] - outer_bbox[0]).max(outer_bbox[3] - outer_bbox[1]);
    let eps = coord_scale.max(span).max(1e-12) * 1e-12;

    if inner_bbox[0] < outer_bbox[0] - eps
        || inner_bbox[2] > outer_bbox[2] + eps
        || inner_bbox[1] < outer_bbox[1] - eps
        || inner_bbox[3] > outer_bbox[3] + eps
    {
        return false;
    }

    // For non-crossing rings, the first vertex strictly off `outer`'s boundary
    // definitively determines containment.
    for &pt in inner {
        if !point_on_ring_boundary(outer, pt, eps) {
            return point_in_planar_ring(outer, pt);
        }
    }
    // If every vertex of `inner` touches `outer`'s boundary (e.g. an inscribed
    // polygon), test edge midpoints instead.
    let n = inner.len();
    for i in 0..n {
        let a = inner[i];
        let b = inner[(i + 1) % n];
        let mid = (0.5 * (a.0 + b.0), 0.5 * (a.1 + b.1));
        if !point_on_ring_boundary(outer, mid, eps) {
            return point_in_planar_ring(outer, mid);
        }
    }
    false
}

struct PlanarRingInfo {
    pts: Vec<(f64, f64)>,
    abs_area: f64,
    signed_area: f64,
    bbox: [f64; 4],
}

/// Classify flat Shapefile polygon rings into outer shells and interior holes
/// (following ESRI's CW-outer / CCW-hole winding rule, with containment-depth
/// fallback when a non-compliant writer emits all-CCW rings), attach each hole
/// to its smallest enclosing outer ring, and reproject to WGS84.
pub(super) fn assemble_shapefile_polygons(
    raw_rings: Vec<Vec<(f64, f64)>>,
    crs: &CrsSpec,
) -> Result<Option<GeoJsonGeometry>, ShapefileError> {
    let infos: Vec<PlanarRingInfo> = raw_rings
        .into_iter()
        .filter_map(|r| {
            let pts = clean_planar_ring(&r);
            if pts.len() < 3 {
                return None;
            }
            let signed_area = planar_ring_signed_area_units2(&pts);
            let abs_area = signed_area.abs();
            if abs_area <= 0.0 {
                return None;
            }
            let bbox = planar_bbox(&pts);
            Some(PlanarRingInfo {
                pts,
                abs_area,
                signed_area,
                bbox,
            })
        })
        .collect();

    if infos.is_empty() {
        return Ok(None);
    }

    // ESRI Shapefile spec: CW (signed_area < 0) = outer, CCW (signed_area > 0) = hole.
    let has_any_cw = infos.iter().any(|r| r.signed_area < 0.0);

    let mut outer_indices: Vec<usize> = Vec::new();
    let mut hole_indices: Vec<usize> = Vec::new();

    if has_any_cw {
        for (idx, info) in infos.iter().enumerate() {
            if info.signed_area < 0.0 {
                outer_indices.push(idx);
            } else {
                hole_indices.push(idx);
            }
        }
    } else {
        // Fallback for non-compliant all-CCW shapefiles: classify by nesting depth.
        for (idx, info) in infos.iter().enumerate() {
            let mut depth = 0usize;
            for (other_idx, other) in infos.iter().enumerate() {
                if other_idx != idx
                    && other.abs_area > info.abs_area
                    && ring_contains_ring(&other.pts, other.bbox, &info.pts, info.bbox)
                {
                    depth += 1;
                }
            }
            if depth.is_multiple_of(2) {
                outer_indices.push(idx);
            } else {
                hole_indices.push(idx);
            }
        }
    }

    let mut assigned_holes: Vec<Vec<usize>> = vec![Vec::new(); outer_indices.len()];
    let mut promoted_outers: Vec<usize> = Vec::new();

    for hole_idx in hole_indices {
        let hole = &infos[hole_idx];
        let mut best_outer: Option<(usize, f64)> = None;
        for (slot, &outer_idx) in outer_indices.iter().enumerate() {
            let outer = &infos[outer_idx];
            if outer.abs_area <= hole.abs_area {
                continue;
            }
            if ring_contains_ring(&outer.pts, outer.bbox, &hole.pts, hole.bbox)
                && best_outer.is_none_or(|(_, best_area)| outer.abs_area < best_area)
            {
                best_outer = Some((slot, outer.abs_area));
            }
        }
        if let Some((slot, _)) = best_outer {
            assigned_holes[slot].push(hole_idx);
        } else {
            // Preserve orphan hole as a standalone polygon rather than dropping data.
            promoted_outers.push(hole_idx);
        }
    }

    let mut polygons: Vec<Polygon> =
        Vec::with_capacity(outer_indices.len() + promoted_outers.len());
    for (slot, outer_idx) in outer_indices.into_iter().enumerate() {
        let exterior = project_planar_ring(&infos[outer_idx].pts, crs)?;
        let mut holes = Vec::with_capacity(assigned_holes[slot].len());
        for &hole_idx in &assigned_holes[slot] {
            holes.push(project_planar_ring(&infos[hole_idx].pts, crs)?);
        }
        polygons.push(Polygon { exterior, holes });
    }
    for orphan_idx in promoted_outers {
        let exterior = project_planar_ring(&infos[orphan_idx].pts, crs)?;
        polygons.push(Polygon::new(exterior));
    }

    match polygons.len() {
        0 => Ok(None),
        1 => Ok(polygons.pop().map(GeoJsonGeometry::Polygon)),
        _ => Ok(Some(GeoJsonGeometry::MultiPolygon(polygons))),
    }
}

fn project_planar_ring(pts: &[(f64, f64)], crs: &CrsSpec) -> Result<Ring, ShapefileError> {
    let mut out: Vec<GeoPoint> = Vec::with_capacity(pts.len());
    for &(x, y) in pts {
        let pt = crs.to_wgs84(x, y).ok_or_else(|| {
            ShapefileError::InvalidFormat(format!(
                "coordinate ({x}, {y}) cannot be reprojected from CRS '{}'",
                crs.label()
            ))
        })?;
        out.push(pt);
    }
    Ok(Ring { points: out })
}
