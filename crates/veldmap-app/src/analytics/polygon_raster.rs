//! Polygon-to-reference-grid projection, scanline pixel-center-in-polygon
//! rasterization (with interior hole subtraction), and geographic
//! point-in-polygon hit testing for linked globe↔chart selection.

use veldmap_core::geo::{
    Frame, GeoJsonFeatureCollection, GeoJsonGeometry, GeoPoint, Polygon, Ring, polygon_area_m2,
    resolve_feature_ids,
};
use veldmap_raster::PixelRect;

use super::types::AoiPolygonInfo;

/// Maximum angular step (degrees) when densifying polygon edges before
/// projecting into `bands[0]` pixel space so curved projections stay accurate.
const MAX_EDGE_STEP_DEG: f64 = 0.25;

/// Maximum densification segments per polygon edge to cap pathological inputs.
const MAX_EDGE_SUBDIVISIONS: usize = 64;

/// A closed 2D ring in continuous reference-grid pixel coordinates.
#[derive(Clone, Debug)]
struct PixelRing {
    pts: Vec<(f64, f64)>,
}

/// One projected polygon (exterior ring minus interior holes) in reference-grid
/// pixel space.
#[derive(Clone, Debug)]
struct ProjectedSimplePolygon {
    exterior: PixelRing,
    holes: Vec<PixelRing>,
}

/// One AOI feature (single `Polygon` or `MultiPolygon`) projected onto the
/// canonical reference raster grid (`bands[0]`).
#[derive(Clone, Debug)]
pub(crate) struct ProjectedAoiPolygon {
    pub(crate) polygon_index: usize,
    pub(crate) bounds: PixelRect,
    parts: Vec<ProjectedSimplePolygon>,
}

impl ProjectedAoiPolygon {
    /// Invoke `visit(px, py)` for every pixel inside `chunk_rect` whose center
    /// `(px + 0.5, py + 0.5)` falls inside any exterior ring and outside all
    /// interior holes of that part.
    pub(crate) fn for_each_covered_pixel(
        &self,
        chunk_rect: PixelRect,
        mut visit: impl FnMut(u32, u32),
    ) {
        let x0 = self.bounds.x0.max(chunk_rect.x0);
        let y0 = self.bounds.y0.max(chunk_rect.y0);
        let x1 = self.bounds.x1().min(chunk_rect.x1());
        let y1 = self.bounds.y1().min(chunk_rect.y1());
        if x0 >= x1 || y0 >= y1 {
            return;
        }

        let mut ext_xs: Vec<f64> = Vec::new();
        let mut hole_xs: Vec<f64> = Vec::new();
        let mut spans: Vec<(u32, u32)> = Vec::new();

        for py in y0..y1 {
            let cy = f64::from(py) + 0.5;
            spans.clear();
            for part in &self.parts {
                ext_xs.clear();
                collect_scanline_crossings(&part.exterior.pts, cy, &mut ext_xs);
                if ext_xs.len() < 2 {
                    continue;
                }
                ext_xs.sort_unstable_by(f64::total_cmp);

                if part.holes.is_empty() {
                    for pair in ext_xs.chunks_exact(2) {
                        push_pixel_span(pair[0], pair[1], x0, x1, &mut spans);
                    }
                } else {
                    // Start with exterior intervals, subtract each hole's intervals.
                    let mut intervals: Vec<(f64, f64)> =
                        ext_xs.chunks_exact(2).map(|p| (p[0], p[1])).collect();
                    for hole in &part.holes {
                        if intervals.is_empty() {
                            break;
                        }
                        hole_xs.clear();
                        collect_scanline_crossings(&hole.pts, cy, &mut hole_xs);
                        if hole_xs.len() < 2 {
                            continue;
                        }
                        hole_xs.sort_unstable_by(f64::total_cmp);
                        for hpair in hole_xs.chunks_exact(2) {
                            subtract_interval(&mut intervals, hpair[0], hpair[1]);
                        }
                    }
                    for (lo, hi) in intervals {
                        push_pixel_span(lo, hi, x0, x1, &mut spans);
                    }
                }
            }

            if spans.is_empty() {
                continue;
            }
            if spans.len() > 1 {
                // Merge overlapping spans across MultiPolygon parts so no pixel
                // is ever double-counted.
                spans.sort_unstable_by_key(|s| s.0);
                let mut write = 0usize;
                for read in 1..spans.len() {
                    let next = spans[read];
                    if next.0 <= spans[write].1 {
                        spans[write].1 = spans[write].1.max(next.1);
                    } else {
                        write += 1;
                        spans[write] = next;
                    }
                }
                spans.truncate(write + 1);
            }
            for &(sx0, sx1) in &spans {
                for px in sx0..sx1 {
                    visit(px, py);
                }
            }
        }
    }
}

/// Convert a continuous scanline interval `[lo, hi]` into integer pixel indices
/// `px` in `[x0, x1)` whose centers `px + 0.5` satisfy `lo <= px + 0.5 < hi`
/// (equivalently `px >= ceil(lo - 0.5)` and `px < ceil(hi - 0.5)`).
#[inline]
fn push_pixel_span(lo: f64, hi: f64, x0: u32, x1: u32, out: &mut Vec<(u32, u32)>) {
    if !(lo.is_finite() && hi.is_finite()) || hi <= lo {
        return;
    }
    let start_f = (lo - 0.5).ceil();
    let end_f = (hi - 0.5).ceil();
    let sx0 = (start_f as i64).clamp(i64::from(x0), i64::from(x1)) as u32;
    let sx1 = (end_f as i64).clamp(i64::from(x0), i64::from(x1)) as u32;
    if sx0 < sx1 {
        out.push((sx0, sx1));
    }
}

/// Collect half-open scanline crossing x-coordinates along `y = cy` for ring
/// `pts` (matching standard half-open edge rule `(y0 <= cy && y1 > cy) || (y1 <= cy && y0 > cy)`
/// so shared vertices are counted exactly once).
fn collect_scanline_crossings(pts: &[(f64, f64)], cy: f64, out: &mut Vec<f64>) {
    let n = pts.len();
    if n < 3 {
        return;
    }
    for i in 0..n {
        let (x0, y0) = pts[i];
        let (x1, y1) = pts[(i + 1) % n];
        if (y0 <= cy && y1 > cy) || (y1 <= cy && y0 > cy) {
            let t = (cy - y0) / (y1 - y0);
            let x = x0 + t * (x1 - x0);
            if x.is_finite() {
                out.push(x);
            }
        }
    }
}

/// Subtract open/closed hole interval `[h_lo, h_hi]` from a list of exterior
/// intervals in place.
fn subtract_interval(intervals: &mut Vec<(f64, f64)>, h_lo: f64, h_hi: f64) {
    if h_hi <= h_lo {
        return;
    }
    let mut next = Vec::with_capacity(intervals.len() + 1);
    for &(lo, hi) in intervals.iter() {
        if h_hi <= lo || h_lo >= hi {
            next.push((lo, hi));
        } else {
            if h_lo > lo {
                next.push((lo, h_lo));
            }
            if h_hi < hi {
                next.push((h_hi, hi));
            }
        }
    }
    *intervals = next;
}

/// Extract all polygon / multi-polygon features from `collection` with
/// deterministic RFC 7946 `Feature.id` / numeric `properties.id` / index
/// fallback identifiers and exact Karney WGS84 geodesic areas.
pub(crate) fn extract_aoi_polygons(collection: &GeoJsonFeatureCollection) -> Vec<AoiPolygonInfo> {
    let resolved_ids = resolve_feature_ids(&collection.features);
    let mut out = Vec::new();
    for (idx, feature) in collection.features.iter().enumerate() {
        let area_m2 = match &feature.geometry {
            GeoJsonGeometry::Polygon(p) => polygon_area_m2(p),
            GeoJsonGeometry::MultiPolygon(ps) => ps.iter().map(polygon_area_m2).sum(),
            _ => continue,
        };
        let id = resolved_ids
            .get(idx)
            .cloned()
            .unwrap_or_else(|| format!("feature_{idx}"));
        let name = feature
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(|| id.clone(), str::to_owned);
        out.push(AoiPolygonInfo {
            polygon_index: out.len(),
            id,
            name,
            area_m2,
            geometry: feature.geometry.clone(),
        });
    }
    out
}

/// Project one [`AoiPolygonInfo`] into continuous pixel coordinates on the
/// canonical reference raster `(frame, width, height)` and compute its clamped
/// integer bounding box (`None` when the polygon does not intersect the raster).
pub(crate) fn project_aoi_polygon_to_grid(
    poly_info: &AoiPolygonInfo,
    frame: &Frame,
    width: u32,
    height: u32,
) -> Option<ProjectedAoiPolygon> {
    if width == 0 || height == 0 {
        return None;
    }
    let raw_polys: &[Polygon] = match &poly_info.geometry {
        GeoJsonGeometry::Polygon(p) => std::slice::from_ref(p),
        GeoJsonGeometry::MultiPolygon(ps) => ps.as_slice(),
        _ => return None,
    };

    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    let mut parts = Vec::with_capacity(raw_polys.len());

    for poly in raw_polys {
        let ext = project_ring_to_pixel_space(&poly.exterior, frame, width, height);
        if ext.pts.len() < 3 {
            continue;
        }
        for &(x, y) in &ext.pts {
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
        let holes = poly
            .holes
            .iter()
            .filter_map(|h| {
                let pr = project_ring_to_pixel_space(h, frame, width, height);
                (pr.pts.len() >= 3).then_some(pr)
            })
            .collect();
        parts.push(ProjectedSimplePolygon {
            exterior: ext,
            holes,
        });
    }

    if parts.is_empty() || !min_x.is_finite() {
        return None;
    }

    let x0 = (min_x.floor() as i64).clamp(0, i64::from(width)) as u32;
    let y0 = (min_y.floor() as i64).clamp(0, i64::from(height)) as u32;
    let x1 = (max_x.ceil() as i64).clamp(0, i64::from(width)) as u32;
    let y1 = (max_y.ceil() as i64).clamp(0, i64::from(height)) as u32;
    let bounds = PixelRect::from_bounds(x0, y0, x1, y1);
    if bounds.is_empty() {
        return None;
    }
    Some(ProjectedAoiPolygon {
        polygon_index: poly_info.polygon_index,
        bounds,
        parts,
    })
}

fn project_ring_to_pixel_space(ring: &Ring, frame: &Frame, width: u32, height: u32) -> PixelRing {
    let w = f64::from(width);
    let h = f64::from(height);
    let src = &ring.points;
    let n = src.len();
    if n < 3 {
        return PixelRing { pts: Vec::new() };
    }
    let mut pts = Vec::with_capacity(n);
    for i in 0..n {
        let a = src[i];
        let b = src[(i + 1) % n];
        if !(a.is_finite() && b.is_finite()) {
            continue;
        }
        let dlat = b.lat - a.lat;
        let dlon = b.lon - a.lon;
        let span_deg = dlat.hypot(dlon);
        let segs = if span_deg > MAX_EDGE_STEP_DEG {
            ((span_deg / MAX_EDGE_STEP_DEG).ceil() as usize).clamp(1, MAX_EDGE_SUBDIVISIONS)
        } else {
            1
        };
        for s in 0..segs {
            let t = (s as f64) / (segs as f64);
            let lat = a.lat + dlat * t;
            let lon = a.lon + dlon * t;
            if let Some((fx, fy)) = frame.fraction_at_unclamped(lat, lon) {
                let px = fx * w;
                let py = fy * h;
                if px.is_finite() && py.is_finite() {
                    pts.push((px, py));
                }
            }
        }
    }
    PixelRing { pts }
}

/// Geographic point-in-polygon test (in WGS84 `(lon, lat)` space with interior
/// hole subtraction) used for clicking a parcel on the globe to highlight/select
/// it in the Analytics chart and table.
pub(crate) fn point_in_geo_geometry(geom: &GeoJsonGeometry, pt: GeoPoint) -> bool {
    match geom {
        GeoJsonGeometry::Polygon(p) => point_in_geo_polygon(p, pt),
        GeoJsonGeometry::MultiPolygon(ps) => ps.iter().any(|p| point_in_geo_polygon(p, pt)),
        _ => false,
    }
}

fn point_in_geo_polygon(poly: &Polygon, pt: GeoPoint) -> bool {
    if !point_in_geo_ring(&poly.exterior.points, pt) {
        return false;
    }
    !poly.holes.iter().any(|h| point_in_geo_ring(&h.points, pt))
}

fn point_in_geo_ring(ring: &[GeoPoint], pt: GeoPoint) -> bool {
    let n = ring.len();
    if n < 3 {
        return false;
    }
    let mut inside = false;
    for i in 0..n {
        let a = ring[i];
        let b = ring[(i + 1) % n];
        if (a.lat <= pt.lat && b.lat > pt.lat) || (b.lat <= pt.lat && a.lat > pt.lat) {
            let x = a.lon + (pt.lat - a.lat) * (b.lon - a.lon) / (b.lat - a.lat);
            if pt.lon < x {
                inside = !inside;
            }
        }
    }
    inside
}

#[cfg(test)]
mod tests {
    use super::*;
    use veldmap_core::geo::{GeoJsonFeature, Projection};

    #[test]
    fn pixel_center_rasterizer_subtracts_interior_hole() {
        // 10x10 UTM raster at 10 m/px: x in [500_000, 500_100], y in [5_000_000, 5_000_100].
        let proj = Projection::from_epsg(32637).expect("UTM 37N");
        let affine = [10.0, 0.0, 500_000.0, 0.0, -10.0, 5_000_100.0];
        let frame = Frame::from_pixel_affine(proj, affine, 10, 10).expect("valid frame");

        let pt = |px: f64, py: f64| {
            let (lat, lon) = frame.geodetic(px / 10.0, py / 10.0);
            GeoPoint::new(lat, lon)
        };
        // Exterior covers pixels [1..9) x [1..9) = 64 pixels.
        // Hole covers pixels [3..7) x [3..7) = 16 pixels.
        // Expected net covered pixels = 48.
        let exterior = Ring {
            points: vec![pt(1.0, 1.0), pt(9.0, 1.0), pt(9.0, 9.0), pt(1.0, 9.0)],
        };
        let hole = Ring {
            points: vec![pt(3.0, 3.0), pt(7.0, 3.0), pt(7.0, 7.0), pt(3.0, 7.0)],
        };
        let geom = GeoJsonGeometry::Polygon(Polygon {
            exterior,
            holes: vec![hole],
        });
        let col = GeoJsonFeatureCollection {
            features: vec![GeoJsonFeature::new(Some("parcel".into()), geom).with_id("P-1")],
        };
        let polys = extract_aoi_polygons(&col);
        assert_eq!(polys.len(), 1);
        assert_eq!(polys[0].id, "P-1");
        let projected = project_aoi_polygon_to_grid(&polys[0], &frame, 10, 10).expect("intersects");

        let mut covered = Vec::new();
        projected.for_each_covered_pixel(PixelRect::new(0, 0, 10, 10), |px, py| {
            covered.push((px, py));
        });
        assert_eq!(covered.len(), 48);
        assert!(!covered.contains(&(4, 4)));
        assert!(covered.contains(&(2, 2)));
        assert!(covered.contains(&(8, 8)));
    }
}
