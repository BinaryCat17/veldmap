//! Pure geometry metrics, primary-ring vertex/midpoint mutators, and handle
//! projection helpers for [`super::VectorEditSession`].

use veldmap_core::geo::{
    CrsSpec, GeoJsonGeometry, GeoPoint, WGS84, geodesic_geometry_area_m2, planar_geometry_area_m2,
    planar_polyline_length_m, polyline_length_m, ring_perimeter_and_area,
};
use veldmap_core::glam::{DMat4, DVec3};

use crate::vectors::labels::project_ecef_to_screen;

use super::types::EditGeometryMetrics;

/// Compute WGS84 Karney + source-CRS planar metrics for any [`GeoJsonGeometry`].
pub(crate) fn compute_geometry_metrics(
    geom: &GeoJsonGeometry,
    crs: &CrsSpec,
) -> EditGeometryMetrics {
    match geom {
        GeoJsonGeometry::Point(p) => EditGeometryMetrics {
            geometry_kind: "Point",
            vertex_count: 1,
            geodesic_length_m: None,
            planar_length_m: None,
            geodesic_perimeter_m: None,
            geodesic_area_m2: None,
            planar_perimeter_m: None,
            planar_area_m2: None,
            planar_warning: None,
            point_coords: Some(*p),
        },
        GeoJsonGeometry::MultiPoint(pts) => EditGeometryMetrics {
            geometry_kind: "MultiPoint",
            vertex_count: pts.len(),
            geodesic_length_m: None,
            planar_length_m: None,
            geodesic_perimeter_m: None,
            geodesic_area_m2: None,
            planar_perimeter_m: None,
            planar_area_m2: None,
            planar_warning: None,
            point_coords: pts.first().copied(),
        },
        GeoJsonGeometry::LineString(pts) => EditGeometryMetrics {
            geometry_kind: "LineString",
            vertex_count: pts.len(),
            geodesic_length_m: Some(polyline_length_m(pts)),
            planar_length_m: planar_polyline_length_m(pts, crs),
            geodesic_perimeter_m: None,
            geodesic_area_m2: None,
            planar_perimeter_m: None,
            planar_area_m2: None,
            planar_warning: None,
            point_coords: None,
        },
        GeoJsonGeometry::MultiLineString(lines) => {
            let vtx: usize = lines.iter().map(Vec::len).sum();
            let geo_len: f64 = lines.iter().map(|l| polyline_length_m(l)).sum();
            let planar_len = if crs.linear_unit_to_metres().is_some() {
                lines.iter().try_fold(0.0_f64, |acc, l| {
                    Some(acc + planar_polyline_length_m(l, crs)?)
                })
            } else {
                None
            };
            EditGeometryMetrics {
                geometry_kind: "MultiLineString",
                vertex_count: vtx,
                geodesic_length_m: Some(geo_len),
                planar_length_m: planar_len,
                geodesic_perimeter_m: None,
                geodesic_area_m2: None,
                planar_perimeter_m: None,
                planar_area_m2: None,
                planar_warning: None,
                point_coords: None,
            }
        }
        GeoJsonGeometry::Polygon(poly) => {
            let ext = ring_perimeter_and_area(&poly.exterior.points);
            let geo_area = geodesic_geometry_area_m2(geom).unwrap_or(ext.area_m2);
            let planar = planar_geometry_area_m2(geom, crs);
            EditGeometryMetrics {
                geometry_kind: "Polygon",
                vertex_count: strip_closing_dup(&poly.exterior.points).len(),
                geodesic_length_m: None,
                planar_length_m: None,
                geodesic_perimeter_m: Some(ext.perimeter_m),
                geodesic_area_m2: Some(geo_area),
                planar_perimeter_m: planar.map(|p| p.perimeter_m),
                planar_area_m2: planar.map(|p| p.area_m2),
                planar_warning: planar.and_then(|p| p.warning),
                point_coords: None,
            }
        }
        GeoJsonGeometry::MultiPolygon(polys) => {
            let vtx: usize = polys
                .iter()
                .map(|p| strip_closing_dup(&p.exterior.points).len())
                .sum();
            let geo_perim: f64 = polys
                .iter()
                .map(|p| ring_perimeter_and_area(&p.exterior.points).perimeter_m)
                .sum();
            let geo_area = geodesic_geometry_area_m2(geom).unwrap_or(0.0);
            let planar = planar_geometry_area_m2(geom, crs);
            EditGeometryMetrics {
                geometry_kind: "MultiPolygon",
                vertex_count: vtx,
                geodesic_length_m: None,
                planar_length_m: None,
                geodesic_perimeter_m: Some(geo_perim),
                geodesic_area_m2: Some(geo_area),
                planar_perimeter_m: planar.map(|p| p.perimeter_m),
                planar_area_m2: planar.map(|p| p.area_m2),
                planar_warning: planar.and_then(|p| p.warning),
                point_coords: None,
            }
        }
    }
}

#[inline]
fn same_geo_point(a: GeoPoint, b: GeoPoint) -> bool {
    (a.lat - b.lat).abs() < 1e-12 && (a.lon - b.lon).abs() < 1e-12
}

/// Strip redundant trailing closing vertex/vertices from a closed polygon ring
/// (as stored by RFC 7946 GeoJSON and Starter Site rectangles) so handles,
/// vertex counts, and mutators agree 1:1.
pub(super) fn strip_closing_dup(mut pts: &[GeoPoint]) -> &[GeoPoint] {
    while pts.len() >= 2 && same_geo_point(pts[0], pts[pts.len() - 1]) {
        pts = &pts[..pts.len() - 1];
    }
    pts
}

pub(super) fn pop_closing_dup(pts: &mut Vec<GeoPoint>) {
    while pts.len() >= 2 && same_geo_point(pts[0], pts[pts.len() - 1]) {
        pts.pop();
    }
}

pub(super) fn dedup_draft_points(points: &[GeoPoint], closed_ring: bool) -> Vec<GeoPoint> {
    let mut out = Vec::with_capacity(points.len());
    for &pt in points {
        if !pt.is_finite() {
            continue;
        }
        if out.last().is_some_and(|&prev| same_geo_point(prev, pt)) {
            continue;
        }
        out.push(pt);
    }
    if closed_ring {
        pop_closing_dup(&mut out);
    }
    out
}

pub(super) fn geometry_primary_points(geom: &GeoJsonGeometry) -> Option<(&[GeoPoint], bool)> {
    match geom {
        GeoJsonGeometry::Point(p) => Some((std::slice::from_ref(p), false)),
        GeoJsonGeometry::MultiPoint(pts) => Some((pts.as_slice(), false)),
        GeoJsonGeometry::LineString(pts) => Some((pts.as_slice(), false)),
        GeoJsonGeometry::MultiLineString(lines) => lines.first().map(|l| (l.as_slice(), false)),
        GeoJsonGeometry::Polygon(poly) => Some((strip_closing_dup(&poly.exterior.points), true)),
        GeoJsonGeometry::MultiPolygon(polys) => polys
            .first()
            .map(|p| (strip_closing_dup(&p.exterior.points), true)),
    }
}

fn geometry_primary_points_mut(geom: &mut GeoJsonGeometry) -> Option<(&mut Vec<GeoPoint>, bool)> {
    match geom {
        GeoJsonGeometry::MultiPoint(pts) => Some((pts, false)),
        GeoJsonGeometry::LineString(pts) => Some((pts, false)),
        GeoJsonGeometry::MultiLineString(lines) => lines.first_mut().map(|l| (l, false)),
        GeoJsonGeometry::Polygon(poly) => Some((&mut poly.exterior.points, true)),
        GeoJsonGeometry::MultiPolygon(polys) => {
            polys.first_mut().map(|p| (&mut p.exterior.points, true))
        }
        GeoJsonGeometry::Point(_) => None,
    }
}

pub(super) fn set_geometry_primary_vertex(
    geom: &mut GeoJsonGeometry,
    vertex_index: usize,
    new_point: GeoPoint,
) -> bool {
    if let GeoJsonGeometry::Point(p) = geom {
        if vertex_index == 0 {
            *p = new_point;
            return true;
        }
        return false;
    }
    let Some((pts, is_closed)) = geometry_primary_points_mut(geom) else {
        return false;
    };
    if vertex_index >= pts.len() {
        return false;
    }
    let was_closed_dup = is_closed && pts.len() >= 2 && same_geo_point(pts[0], pts[pts.len() - 1]);
    pts[vertex_index] = new_point;
    if was_closed_dup {
        let last = pts.len() - 1;
        if vertex_index == 0 {
            pts[last] = new_point;
        } else if vertex_index == last {
            pts[0] = new_point;
        }
    }
    true
}

pub(super) fn insert_geometry_primary_midpoint(
    geom: &mut GeoJsonGeometry,
    insert_after: usize,
) -> Option<usize> {
    let (pts, is_closed) = geometry_primary_points_mut(geom)?;
    if pts.len() < 2 {
        return None;
    }
    // Strip duplicate closing vertex on polygons before inserting so rings
    // stay normalized.
    if is_closed {
        pop_closing_dup(pts);
    }
    let seg_count = if is_closed { pts.len() } else { pts.len() - 1 };
    if insert_after >= seg_count {
        return None;
    }
    let a = pts[insert_after];
    let b = pts[(insert_after + 1) % pts.len()];
    let mid = midpoint_geo(a, b);
    let new_idx = insert_after + 1;
    pts.insert(new_idx, mid);
    Some(new_idx)
}

pub(super) fn delete_geometry_primary_vertex(
    geom: &mut GeoJsonGeometry,
    vertex_index: usize,
) -> Result<usize, String> {
    if matches!(geom, GeoJsonGeometry::Point(_)) {
        return Err(
            "Cannot delete the sole vertex of a Point; delete the feature instead.".to_owned(),
        );
    }
    let Some((pts, is_closed)) = geometry_primary_points_mut(geom) else {
        return Err("Selected geometry has no editable vertices.".to_owned());
    };
    if is_closed {
        pop_closing_dup(pts);
    }
    let min_allowed = if is_closed { 3 } else { 2 };
    if pts.len() <= min_allowed {
        return Err(if is_closed {
            "A polygon ring must keep at least 3 vertices.".to_owned()
        } else {
            "A polyline must keep at least 2 vertices.".to_owned()
        });
    }
    if vertex_index >= pts.len() {
        return Err("Selected vertex index is out of range.".to_owned());
    }
    pts.remove(vertex_index);
    Ok(pts.len())
}

pub(super) fn midpoint_geo(a: GeoPoint, b: GeoPoint) -> GeoPoint {
    // Antimeridian-safe midpoint in geographic degrees.
    let mut dlon = b.lon - a.lon;
    if dlon > 180.0 {
        dlon -= 360.0;
    } else if dlon < -180.0 {
        dlon += 360.0;
    }
    let lon = ((a.lon + dlon * 0.5 + 180.0).rem_euclid(360.0)) - 180.0;
    let lat = ((a.lat + b.lat) * 0.5).clamp(-90.0, 90.0);
    GeoPoint::new(lat, lon)
}

pub(super) fn project_geo_to_screen(
    pt: GeoPoint,
    vp: &DMat4,
    eye: DVec3,
    viewport_rect: [f32; 4],
) -> Option<[f32; 2]> {
    if !pt.is_finite() {
        return None;
    }
    let (ecef_m, normal) = WGS84.surface_ecef_and_normal(pt.lat, pt.lon);
    project_ecef_to_screen(ecef_m, normal, vp, eye, viewport_rect, 1.05)
}
