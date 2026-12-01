//! Exact WGS84 ellipsoidal geodesic calculations via Karney's algorithm
//! (`geographiclib-rs`, MIT).
//!
//! Used for interactive distance/area measurement tools, polygon perimeter and
//! area computation (including holes), and geodesic arc densification for
//! vector rendering on the smooth WGS84 ellipsoid.

use geographiclib_rs::{
    Geodesic, GeodesicLine, InverseGeodesic, PolygonArea, Winding, geodesic_capability as caps,
};

use super::crs::CrsSpec;
use super::geojson::GeoJsonGeometry;
use super::shapes::{GeoPoint, Polygon, dedup_geo_ring};

/// Result of Karney's inverse geodesic problem between two WGS84 points.
#[derive(Clone, Copy, PartialEq, Debug)]
struct GeodesicInverse {
    /// Shortest ellipsoidal distance along WGS84 in metres.
    distance_m: f64,
    /// Forward azimuth at the starting point in degrees (`[-180, 180]`, clockwise from North).
    azimuth1_deg: f64,
}

/// Result of geodesic polygon measurement.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct GeodesicPolygonMeasurement {
    /// Exterior (or total ring) geodesic perimeter in metres.
    pub perimeter_m: f64,
    /// Unsigned ellipsoidal area on WGS84 in square metres.
    pub area_m2: f64,
}

/// Distortion warning attached to a planar (source-CRS) area computation.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PlanarAreaWarning {
    /// Spherical Web Mercator (`EPSG:3857`) exaggerates planar areas by
    /// `sec²(latitude)` (2× at 45°, 4× at 60°); prefer WGS84 geodesic area.
    WebMercatorDistortion,
}

/// Result of planar (source-CRS shoelace) polygon measurement converted to SI
/// metres / square metres via [`CrsSpec::linear_unit_to_metres`].
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct PlanarPolygonMeasurement {
    /// Planar perimeter in metres (`source_units * linear_unit_to_metres`).
    pub perimeter_m: f64,
    /// Unsigned planar shoelace area in square metres
    /// (`source_units² * linear_unit_to_metres²`).
    pub area_m2: f64,
    /// Optional distortion warning (e.g. `EPSG:3857` Web Mercator).
    pub warning: Option<PlanarAreaWarning>,
}

/// Shortest ellipsoidal distance between two WGS84 points in metres.
fn geodesic_distance_m(lat1_deg: f64, lon1_deg: f64, lat2_deg: f64, lon2_deg: f64) -> f64 {
    if !(lat1_deg.is_finite()
        && lon1_deg.is_finite()
        && lat2_deg.is_finite()
        && lon2_deg.is_finite())
    {
        return 0.0;
    }
    let g = Geodesic::wgs84();
    let d: f64 = g.inverse(lat1_deg, lon1_deg, lat2_deg, lon2_deg);
    if d.is_finite() { d.max(0.0) } else { 0.0 }
}

/// Solve Karney's inverse geodesic problem on WGS84.
fn geodesic_inverse(lat1_deg: f64, lon1_deg: f64, lat2_deg: f64, lon2_deg: f64) -> GeodesicInverse {
    let g = Geodesic::wgs84();
    let (distance_m, azimuth1_deg, _azimuth2_deg, _arc_deg): (f64, f64, f64, f64) =
        g.inverse(lat1_deg, lon1_deg, lat2_deg, lon2_deg);
    GeodesicInverse {
        distance_m: if distance_m.is_finite() {
            distance_m.max(0.0)
        } else {
            0.0
        },
        azimuth1_deg: if azimuth1_deg.is_finite() {
            azimuth1_deg
        } else {
            0.0
        },
    }
}

/// Total WGS84 geodesic length in metres of an open polyline.
pub fn polyline_length_m(points: &[GeoPoint]) -> f64 {
    points
        .windows(2)
        .map(|w| geodesic_distance_m(w[0].lat, w[0].lon, w[1].lat, w[1].lon))
        .sum()
}

/// Project an open WGS84 polyline into `crs` and compute its planar
/// (source-CRS) length in SI metres (`source_units * linear_unit_to_metres`).
///
/// Returns `None` for geographic CRSs or if any finite vertex fails projection
/// into `crs`.
pub fn planar_polyline_length_m(points: &[GeoPoint], crs: &CrsSpec) -> Option<f64> {
    let unit_m = crs.linear_unit_to_metres()?;
    let mut projected = Vec::with_capacity(points.len());
    for &pt in points {
        if !pt.is_finite() {
            continue;
        }
        projected.push(crs.from_wgs84(pt)?);
    }
    if projected.len() < 2 {
        return Some(0.0);
    }
    let mut total_units = 0.0;
    for w in projected.windows(2) {
        let seg = (w[1].0 - w[0].0).hypot(w[1].1 - w[0].1);
        if seg.is_finite() {
            total_units += seg;
        }
    }
    let len_m = total_units * unit_m;
    Some(if len_m.is_finite() {
        len_m.max(0.0)
    } else {
        0.0
    })
}

fn compute_ring_polygon_area(pts: &[GeoPoint]) -> (f64, f64) {
    let g = Geodesic::wgs84();
    let mut pa = PolygonArea::new(&g, Winding::CounterClockwise);
    for p in pts {
        pa.add_point(p.lat, p.lon);
    }
    let (perimeter_m, signed_area_m2, _) = pa.compute(true);
    (perimeter_m, signed_area_m2)
}

/// Exact WGS84 ellipsoidal perimeter (m) and unsigned area (m²) of a closed
/// ring (automatically tolerating either clockwise or counter-clockwise winding
/// and optional duplicate closing vertex).
pub fn ring_perimeter_and_area(ring: &[GeoPoint]) -> GeodesicPolygonMeasurement {
    let pts = dedup_geo_ring(ring);
    if pts.len() < 3 {
        return GeodesicPolygonMeasurement {
            perimeter_m: polyline_length_m(&pts),
            area_m2: 0.0,
        };
    }
    let (perimeter_m, signed_area_m2) = compute_ring_polygon_area(&pts);
    GeodesicPolygonMeasurement {
        perimeter_m: if perimeter_m.is_finite() {
            perimeter_m.max(0.0)
        } else {
            0.0
        },
        area_m2: if signed_area_m2.is_finite() {
            signed_area_m2.abs()
        } else {
            0.0
        },
    }
}

/// Exact WGS84 ellipsoidal area in square metres of a [`Polygon`], subtracting
/// the unsigned geodesic areas of all interior holes (clamped to `>= 0.0`).
pub fn polygon_area_m2(polygon: &Polygon) -> f64 {
    let exterior = ring_perimeter_and_area(&polygon.exterior.points).area_m2;
    let holes: f64 = polygon
        .holes
        .iter()
        .map(|h| ring_perimeter_and_area(&h.points).area_m2)
        .sum();
    let net = exterior - holes;
    if net.is_finite() { net.max(0.0) } else { 0.0 }
}

/// Exact WGS84 ellipsoidal area in square metres of a [`GeoJsonGeometry`]
/// (`Polygon` or `MultiPolygon`), or `None` for non-areal geometries.
pub fn geodesic_geometry_area_m2(geom: &GeoJsonGeometry) -> Option<f64> {
    match geom {
        GeoJsonGeometry::Polygon(p) => Some(polygon_area_m2(p)),
        GeoJsonGeometry::MultiPolygon(ps) => Some(ps.iter().map(polygon_area_m2).sum()),
        _ => None,
    }
}

/// Signed planar shoelace area in native 2D units² (positive for
/// counter-clockwise rings, negative for clockwise rings).
///
/// Coordinates are shifted relative to the first finite vertex to avoid
/// catastrophic floating-point cancellation at large false eastings/northings
/// (e.g., UTM or State Plane grids).
pub fn planar_ring_signed_area_units2(ring: &[(f64, f64)]) -> f64 {
    let finite: Vec<(f64, f64)> = ring
        .iter()
        .copied()
        .filter(|(x, y)| x.is_finite() && y.is_finite())
        .collect();
    if finite.len() < 3 {
        return 0.0;
    }
    let (x0, y0) = finite[0];
    let mut sum = 0.0;
    let n = finite.len();
    for i in 0..n {
        let (ax, ay) = (finite[i].0 - x0, finite[i].1 - y0);
        let (bx, by) = (finite[(i + 1) % n].0 - x0, finite[(i + 1) % n].1 - y0);
        sum += ax * by - bx * ay;
    }
    if sum.is_finite() { 0.5 * sum } else { 0.0 }
}

fn planar_ring_perimeter_units(ring: &[(f64, f64)]) -> f64 {
    let finite: Vec<(f64, f64)> = ring
        .iter()
        .copied()
        .filter(|(x, y)| x.is_finite() && y.is_finite())
        .collect();
    if finite.len() < 2 {
        return 0.0;
    }
    let n = finite.len();
    let mut total = 0.0;
    for i in 0..n {
        let (ax, ay) = finite[i];
        let (bx, by) = finite[(i + 1) % n];
        let seg = (bx - ax).hypot(by - ay);
        if seg.is_finite() {
            total += seg;
        }
    }
    total
}

/// Planar (source-CRS) perimeter (m) and unsigned shoelace area (m²) of a
/// closed 2D ring given in `crs`'s native linear units.
///
/// Returns `None` for geographic (degree-based) CRSs where planar shoelace area
/// is undefined. Flags [`PlanarAreaWarning::WebMercatorDistortion`] on both
/// [`super::Projection::WebMercator`] and WKT/PROJ-loaded `EPSG:3857`.
pub fn planar_ring_perimeter_and_area(
    ring: &[(f64, f64)],
    crs: &CrsSpec,
) -> Option<PlanarPolygonMeasurement> {
    let unit_m = crs.linear_unit_to_metres()?;
    let perimeter_m = planar_ring_perimeter_units(ring) * unit_m;
    let area_m2 = planar_ring_signed_area_units2(ring).abs() * (unit_m * unit_m);
    Some(PlanarPolygonMeasurement {
        perimeter_m: if perimeter_m.is_finite() {
            perimeter_m.max(0.0)
        } else {
            0.0
        },
        area_m2: if area_m2.is_finite() {
            area_m2.max(0.0)
        } else {
            0.0
        },
        warning: crs
            .is_web_mercator()
            .then_some(PlanarAreaWarning::WebMercatorDistortion),
    })
}

/// Planar (source-CRS) measurement of a polygon given as native CRS rings
/// (`exterior` + `holes`), subtracting interior hole areas.
///
/// Returns `None` for geographic CRSs.
pub fn planar_polygon_measurement(
    exterior: &[(f64, f64)],
    holes: &[&[(f64, f64)]],
    crs: &CrsSpec,
) -> Option<PlanarPolygonMeasurement> {
    let unit_m = crs.linear_unit_to_metres()?;
    let scale_area = unit_m * unit_m;
    let ext_area = planar_ring_signed_area_units2(exterior).abs() * scale_area;
    let holes_area: f64 = holes
        .iter()
        .map(|h| planar_ring_signed_area_units2(h).abs() * scale_area)
        .sum();
    let net_area = (ext_area - holes_area).max(0.0);
    let perimeter_m = planar_ring_perimeter_units(exterior) * unit_m;
    Some(PlanarPolygonMeasurement {
        perimeter_m: if perimeter_m.is_finite() {
            perimeter_m.max(0.0)
        } else {
            0.0
        },
        area_m2: if net_area.is_finite() { net_area } else { 0.0 },
        warning: crs
            .is_web_mercator()
            .then_some(PlanarAreaWarning::WebMercatorDistortion),
    })
}

fn project_ring_to_crs(ring: &[GeoPoint], crs: &CrsSpec) -> Option<Vec<(f64, f64)>> {
    let pts = dedup_geo_ring(ring);
    if pts.len() < 3 {
        return Some(Vec::new());
    }
    let mut out = Vec::with_capacity(pts.len());
    for pt in pts {
        out.push(crs.from_wgs84(pt)?);
    }
    Some(out)
}

/// Project a WGS84 [`Polygon`] into `crs` and compute its planar (source-CRS)
/// shoelace area and exterior perimeter in SI metres.
///
/// Returns `None` for geographic CRSs or if any vertex fails projection into
/// `crs`.
pub fn planar_wgs84_polygon_measurement(
    polygon: &Polygon,
    crs: &CrsSpec,
) -> Option<PlanarPolygonMeasurement> {
    let _ = crs.linear_unit_to_metres()?;
    let ext = project_ring_to_crs(&polygon.exterior.points, crs)?;
    let mut holes_buf: Vec<Vec<(f64, f64)>> = Vec::with_capacity(polygon.holes.len());
    for hole in &polygon.holes {
        holes_buf.push(project_ring_to_crs(&hole.points, crs)?);
    }
    let hole_slices: Vec<&[(f64, f64)]> = holes_buf.iter().map(Vec::as_slice).collect();
    planar_polygon_measurement(&ext, &hole_slices, crs)
}

/// Project a WGS84 [`GeoJsonGeometry`] (`Polygon` or `MultiPolygon`) into `crs`
/// and compute its planar (source-CRS) shoelace area and exterior perimeter.
///
/// Returns `None` for geographic CRSs, non-areal geometries, or projection
/// failure.
pub fn planar_geometry_area_m2(
    geom: &GeoJsonGeometry,
    crs: &CrsSpec,
) -> Option<PlanarPolygonMeasurement> {
    let _ = crs.linear_unit_to_metres()?;
    let warning = crs
        .is_web_mercator()
        .then_some(PlanarAreaWarning::WebMercatorDistortion);
    match geom {
        GeoJsonGeometry::Polygon(p) => planar_wgs84_polygon_measurement(p, crs),
        GeoJsonGeometry::MultiPolygon(ps) => {
            let mut perimeter_m = 0.0;
            let mut area_m2 = 0.0;
            for p in ps {
                let m = planar_wgs84_polygon_measurement(p, crs)?;
                perimeter_m += m.perimeter_m;
                area_m2 += m.area_m2;
            }
            Some(PlanarPolygonMeasurement {
                perimeter_m,
                area_m2,
                warning,
            })
        }
        _ => None,
    }
}

/// Signed ellipsoidal area (m²) of a ring with counter-clockwise = positive
/// (folded into `(-A_earth/2, +A_earth/2]` by `PolygonArea::compute(true)`).
pub(super) fn ring_signed_area_m2(ring: &[GeoPoint]) -> f64 {
    let pts = dedup_geo_ring(ring);
    if pts.len() < 3 {
        return 0.0;
    }
    let (_, signed_area_m2) = compute_ring_polygon_area(&pts);
    if signed_area_m2.is_finite() {
        signed_area_m2
    } else {
        0.0
    }
}

/// Conservative fast-path predicate checking whether the WGS84 geodesic arc
/// between `from` and `to` is strictly shorter than `step_deg` (and `< 0.5°`),
/// letting short parcel/building edges bypass full Karney inverse solves.
///
/// On WGS84, the maximum meridional radius of curvature is at the pole
/// (`M(90°) = a² / b ≈ 1.003364 * a`), so `arc_deg <= 1.005 * hypot(dlat, dlon)`
/// holds globally after antimeridian unwinding.
#[inline]
pub(super) fn is_short_geodesic_edge(from: GeoPoint, to: GeoPoint, max_chord_deg: f64) -> bool {
    if !(from.is_finite() && to.is_finite()) {
        return false;
    }
    let step_deg = if max_chord_deg.is_finite() {
        max_chord_deg.clamp(0.05, 10.0)
    } else {
        2.0
    };
    let fast_limit = step_deg.min(0.5);
    let dlat = (to.lat - from.lat).abs();
    if dlat >= fast_limit {
        return false;
    }
    let dlon = (super::geodesy::unwind(from.lon, to.lon) - from.lon).abs();
    if dlon >= fast_limit {
        return false;
    }
    dlat.hypot(dlon) * 1.005 <= fast_limit
}

/// Sample points along the WGS84 geodesic connecting `from` to `to` so that
/// consecutive samples are separated by at most `max_chord_deg` degrees of arc
/// (clamped to `[0.05, 10.0]` degrees and capped at `256` segments).
pub(super) fn sample_geodesic_arc(
    from: GeoPoint,
    to: GeoPoint,
    max_chord_deg: f64,
) -> Vec<GeoPoint> {
    if !(from.is_finite() && to.is_finite()) {
        return Vec::new();
    }
    if is_short_geodesic_edge(from, to, max_chord_deg) {
        return vec![from, to];
    }
    let inv = geodesic_inverse(from.lat, from.lon, to.lat, to.lon);
    if inv.distance_m <= 1e-6 {
        return vec![from, to];
    }
    let step_deg = if max_chord_deg.is_finite() {
        max_chord_deg.clamp(0.05, 10.0)
    } else {
        2.0
    };
    let arc_deg = (inv.distance_m / super::geodesy::SEMI_MAJOR_M).to_degrees();
    let segments = ((arc_deg / step_deg).ceil() as usize).clamp(1, 256);
    if segments <= 1 {
        return vec![from, to];
    }
    let g = Geodesic::wgs84();
    let line = GeodesicLine::new(&g, from.lat, from.lon, inv.azimuth1_deg, None, None, None);
    let mut out = Vec::with_capacity(segments + 1);
    out.push(from);
    for i in 1..segments {
        let dist = inv.distance_m * (i as f64 / segments as f64);
        let (_a12, lat, lon, ..) =
            line._gen_position(false, dist, caps::LATITUDE | caps::LONGITUDE);
        if lat.is_finite() && lon.is_finite() {
            out.push(GeoPoint::new(lat, lon));
        }
    }
    out.push(to);
    out
}

#[cfg(test)]
#[path = "geodesic_tests.rs"]
mod tests;
