//! Shared pixel-center hole-aware polygon scanline rasterizer projected onto
//! a canonical raster `(Frame, width, height)` grid.
//!
//! Shared across `crate::analytics` (zonal statistics) and
//! `crate::export::geotiff` (Active AOI GeoTIFF clipping) so both subsystems
//! apply identical pixel-center inclusion and hole-subtraction rules with zero
//! `export -> analytics` coupling.

use std::collections::HashSet;

use veldmap_core::geo::{FeatureTable, Frame, GeoJsonGeometry, Polygon, Ring};
use veldmap_raster::PixelRect;

use super::super::dem_mosaic::GeocellCoord;

/// Maximum angular step (degrees) when densifying polygon edges before
/// projecting into pixel space so curved projections stay accurate.
const MAX_EDGE_STEP_DEG: f64 = 0.25;

/// Maximum densification segments per polygon edge to cap pathological inputs.
const MAX_EDGE_SUBDIVISIONS: usize = 64;

#[inline]
fn unwind_lon_deg(reference: f64, lon: f64) -> f64 {
    reference + ((lon - reference + 180.0).rem_euclid(360.0) - 180.0)
}

#[inline]
fn wrap_lon_deg(lon: f64) -> f64 {
    let w = (lon + 180.0).rem_euclid(360.0) - 180.0;
    if w == -180.0 && lon > 0.0 { 180.0 } else { w }
}

/// Enumerate all unique `1°×1°` [`GeocellCoord`]s intersected by `polys`,
/// unwinding antimeridian-crossing rings cleanly and rejecting sets larger
/// than `max_cells` with `Err(count)`.
fn polygons_geocells<'a>(
    polys: impl Iterator<Item = &'a Polygon>,
    max_cells: usize,
) -> Result<Vec<GeocellCoord>, usize> {
    let mut seen: HashSet<GeocellCoord> = HashSet::new();
    let mut out: Vec<GeocellCoord> = Vec::new();
    for poly in polys {
        let pts = &poly.exterior.points;
        let Some(first) = pts.iter().copied().find(|p| p.is_finite()) else {
            continue;
        };
        let mut min_lat = first.lat;
        let mut max_lat = first.lat;
        let mut cur_lon = first.lon;
        let mut min_lon = cur_lon;
        let mut max_lon = cur_lon;
        for &pt in pts {
            if !pt.is_finite() {
                continue;
            }
            min_lat = min_lat.min(pt.lat);
            max_lat = max_lat.max(pt.lat);
            cur_lon = unwind_lon_deg(cur_lon, pt.lon);
            min_lon = min_lon.min(cur_lon);
            max_lon = max_lon.max(cur_lon);
        }
        let span = max_lon - min_lon;
        let (west, east) = if span >= 360.0 - 1e-9 {
            (-180.0, 180.0)
        } else {
            (wrap_lon_deg(min_lon), wrap_lon_deg(max_lon))
        };
        let cells = GeocellCoord::geocells_for_bbox(west, min_lat, east, max_lat, max_cells)?;
        for c in cells {
            if seen.insert(c) {
                out.push(c);
                if out.len() > max_cells {
                    return Err(out.len());
                }
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Enumerate all unique `1°×1°` [`GeocellCoord`]s intersected by polygon /
/// multi-polygon features in `table`.
pub(crate) fn table_geocells(
    table: &FeatureTable,
    max_cells: usize,
) -> Result<Vec<GeocellCoord>, usize> {
    let polys = table.geometries().iter().flatten().flat_map(|g| match g {
        GeoJsonGeometry::Polygon(p) => std::slice::from_ref(p).iter(),
        GeoJsonGeometry::MultiPolygon(ps) => ps.iter(),
        _ => [].iter(),
    });
    polygons_geocells(polys, max_cells)
}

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

/// Projected polygon mask (one or more exterior rings with interior hole
/// subtraction) in reference-grid pixel coordinates.
#[derive(Clone, Debug)]
pub(crate) struct ProjectedPolygonMask {
    pub(crate) bounds: PixelRect,
    parts: Vec<ProjectedSimplePolygon>,
}

impl ProjectedPolygonMask {
    /// Project a single `Polygon` or `MultiPolygon` [`GeoJsonGeometry`] onto
    /// `(frame, width, height)`. Returns `None` if non-polygonal or disjoint.
    pub(crate) fn from_geometry(
        geometry: &GeoJsonGeometry,
        frame: &Frame,
        width: u32,
        height: u32,
    ) -> Option<Self> {
        let raw_polys: &[Polygon] = match geometry {
            GeoJsonGeometry::Polygon(p) => std::slice::from_ref(p),
            GeoJsonGeometry::MultiPolygon(ps) => ps.as_slice(),
            _ => return None,
        };
        Self::from_polygons(raw_polys.iter(), frame, width, height)
    }

    /// Project the union of all polygon/multi-polygon features in `table`
    /// onto `(frame, width, height)`. Returns `None` if no polygon intersects.
    pub(crate) fn from_table(
        table: &FeatureTable,
        frame: &Frame,
        width: u32,
        height: u32,
    ) -> Option<Self> {
        let polys = table.geometries().iter().flatten().flat_map(|g| match g {
            GeoJsonGeometry::Polygon(p) => std::slice::from_ref(p).iter(),
            GeoJsonGeometry::MultiPolygon(ps) => ps.iter(),
            _ => [].iter(),
        });
        Self::from_polygons(polys, frame, width, height)
    }

    fn from_polygons<'a>(
        raw_polys: impl Iterator<Item = &'a Polygon>,
        frame: &Frame,
        width: u32,
        height: u32,
    ) -> Option<Self> {
        if width == 0 || height == 0 {
            return None;
        }
        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        let mut parts = Vec::new();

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
        Some(Self { bounds, parts })
    }

    /// Invoke `visit(px, py)` for every pixel inside `rect` whose center
    /// `(px + 0.5, py + 0.5)` falls inside any exterior ring and outside all
    /// interior holes of that part (deduplicated across overlapping parts).
    pub(crate) fn for_each_covered_pixel(&self, rect: PixelRect, mut visit: impl FnMut(u32, u32)) {
        let x0 = self.bounds.x0.max(rect.x0);
        let y0 = self.bounds.y0.max(rect.y0);
        let x1 = self.bounds.x1().min(rect.x1());
        let y1 = self.bounds.y1().min(rect.y1());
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
                    for pair in ext_xs.as_chunks::<2>().0 {
                        push_pixel_span(pair[0], pair[1], x0, x1, &mut spans);
                    }
                } else {
                    let mut intervals: Vec<(f64, f64)> = ext_xs
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|p| (p[0], p[1]))
                        .collect();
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
                        for hpair in hole_xs.as_chunks::<2>().0 {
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
        let b_lon_unwound = unwind_lon_deg(a.lon, b.lon);
        let dlon = b_lon_unwound - a.lon;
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

#[cfg(test)]
mod tests {
    use super::*;
    use veldmap_core::geo::{GeoPoint, Projection};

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
        let mask = ProjectedPolygonMask::from_geometry(&geom, &frame, 10, 10).expect("intersects");

        let mut covered = Vec::new();
        mask.for_each_covered_pixel(PixelRect::new(0, 0, 10, 10), |px, py| {
            covered.push((px, py));
        });
        assert_eq!(covered.len(), 48);
        assert!(!covered.contains(&(4, 4)));
        assert!(covered.contains(&(2, 2)));
        assert!(covered.contains(&(8, 8)));
    }
}
