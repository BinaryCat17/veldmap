//! Shared pixel-center hole-aware polygon scanline rasterizer projected onto
//! a canonical raster `(Frame, width, height)` grid.
//!
//! Shared across `crate::analytics` (zonal statistics) and
//! `crate::export::geotiff` (Active AOI GeoTIFF clipping) so both subsystems
//! apply identical pixel-center inclusion and hole-subtraction rules with zero
//! `export -> analytics` coupling.

use std::collections::HashSet;

use veldmap_core::geo::{FeatureTable, Frame, GeoJsonGeometry, Polygon, Ring};
use veldmap_core::sync::CancelToken;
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

/// Outcome of [`ProjectedPolygonMask::count_covered_pixels_bounded`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MaskedPixelCount {
    /// Exact scanline-covered pixel count is `<= limit`.
    WithinLimit(u64),
    /// Exact scanline-covered pixel count exceeded `limit` (reports count at abort).
    ExceededLimit(u64),
    /// Scanline edge-row operation budget exceeded before finishing.
    ExceededComplexity,
    /// Aborted early due to cooperative [`CancelToken`].
    Cancelled,
}

/// Abort reason for [`ProjectedPolygonMask::mark_intersecting_rects`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MaskSweepAbort {
    ExceededComplexity,
    Cancelled,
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

    /// Total polygon ring edges evaluated per scanline row (`>= 1`).
    fn edges_per_row(&self) -> u64 {
        self.parts
            .iter()
            .map(|p| {
                let holes: usize = p.holes.iter().map(|h| h.pts.len()).sum();
                (p.exterior.pts.len() + holes) as u64
            })
            .sum::<u64>()
            .max(1)
    }

    /// Populate `spans` with sorted, merged half-open `[sx0, sx1)` pixel-x
    /// spans covered on row `py` inside `[x0, x1)`.
    fn row_covered_spans(
        &self,
        py: u32,
        x0: u32,
        x1: u32,
        ext_xs: &mut Vec<f64>,
        hole_xs: &mut Vec<f64>,
        spans: &mut Vec<(u32, u32)>,
    ) {
        let cy = f64::from(py) + 0.5;
        spans.clear();
        for part in &self.parts {
            ext_xs.clear();
            collect_scanline_crossings(&part.exterior.pts, cy, ext_xs);
            if ext_xs.len() < 2 {
                continue;
            }
            ext_xs.sort_unstable_by(f64::total_cmp);

            if part.holes.is_empty() {
                for pair in ext_xs.as_chunks::<2>().0 {
                    push_pixel_span(pair[0], pair[1], x0, x1, spans);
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
                    collect_scanline_crossings(&hole.pts, cy, hole_xs);
                    if hole_xs.len() < 2 {
                        continue;
                    }
                    hole_xs.sort_unstable_by(f64::total_cmp);
                    for hpair in hole_xs.as_chunks::<2>().0 {
                        subtract_interval(&mut intervals, hpair[0], hpair[1]);
                    }
                }
                for (lo, hi) in intervals {
                    push_pixel_span(lo, hi, x0, x1, spans);
                }
            }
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
    }

    /// Count exact scanline-covered pixels (respecting holes and deduplicating
    /// overlapping parts), aborting early if the count exceeds `limit`, the
    /// cumulative `edge_row_ops` budget exceeds `max_edge_row_ops`, or `cancel`
    /// triggers (checked every 1,024 rows).
    pub(crate) fn count_covered_pixels_bounded(
        &self,
        limit: u64,
        max_edge_row_ops: u64,
        edge_row_ops: &mut u64,
        cancel: &CancelToken,
    ) -> MaskedPixelCount {
        let x0 = self.bounds.x0;
        let y0 = self.bounds.y0;
        let x1 = self.bounds.x1();
        let y1 = self.bounds.y1();
        if x0 >= x1 || y0 >= y1 {
            return MaskedPixelCount::WithinLimit(0);
        }

        let per_row_ops = self.edges_per_row();
        let mut ext_xs: Vec<f64> = Vec::new();
        let mut hole_xs: Vec<f64> = Vec::new();
        let mut spans: Vec<(u32, u32)> = Vec::new();
        let mut total = 0u64;

        for py in y0..y1 {
            if ((py - y0) & 1023) == 0 && cancel.is_cancelled() {
                return MaskedPixelCount::Cancelled;
            }
            *edge_row_ops = edge_row_ops.saturating_add(per_row_ops);
            if *edge_row_ops > max_edge_row_ops {
                return MaskedPixelCount::ExceededComplexity;
            }
            self.row_covered_spans(py, x0, x1, &mut ext_xs, &mut hole_xs, &mut spans);
            for &(sx0, sx1) in &spans {
                total = total.saturating_add(u64::from(sx1 - sx0));
                if total > limit {
                    return MaskedPixelCount::ExceededLimit(total);
                }
            }
        }
        MaskedPixelCount::WithinLimit(total)
    }

    /// Return whether at least one covered pixel center falls inside `rect`.
    #[cfg(test)]
    pub(crate) fn intersects_rect(&self, rect: PixelRect) -> bool {
        let x0 = self.bounds.x0.max(rect.x0);
        let y0 = self.bounds.y0.max(rect.y0);
        let x1 = self.bounds.x1().min(rect.x1());
        let y1 = self.bounds.y1().min(rect.y1());
        if x0 >= x1 || y0 >= y1 {
            return false;
        }

        let mut ext_xs: Vec<f64> = Vec::new();
        let mut hole_xs: Vec<f64> = Vec::new();
        let mut spans: Vec<(u32, u32)> = Vec::new();
        for py in y0..y1 {
            self.row_covered_spans(py, x0, x1, &mut ext_xs, &mut hole_xs, &mut spans);
            if !spans.is_empty() {
                return true;
            }
        }
        false
    }

    /// Single-pass scanline intersection sweep: marks `hits[i] = true` for
    /// every `rects[i]` containing at least one covered pixel center of `self`.
    ///
    /// Sweeps each active scanline row at most once (`O(rows × edges)` instead
    /// of `O(tile_cols × rows × edges)`), skips rows with no remaining unmarked
    /// rects, enforces `max_edge_row_ops`, and checks `cancel` every 1,024 rows.
    pub(crate) fn mark_intersecting_rects(
        &self,
        rects: &[PixelRect],
        hits: &mut [bool],
        max_edge_row_ops: u64,
        edge_row_ops: &mut u64,
        cancel: &CancelToken,
    ) -> Result<(), MaskSweepAbort> {
        debug_assert_eq!(rects.len(), hits.len());
        let mut pending: Vec<(usize, PixelRect)> = rects
            .iter()
            .enumerate()
            .filter_map(|(idx, &r)| {
                if hits[idx] {
                    return None;
                }
                self.bounds.intersect(r).map(|inter| (idx, inter))
            })
            .collect();
        if pending.is_empty() {
            return Ok(());
        }
        pending.sort_unstable_by_key(|(_, r)| (r.y0, r.x0));

        let per_row_ops = self.edges_per_row();
        let mut ext_xs: Vec<f64> = Vec::new();
        let mut hole_xs: Vec<f64> = Vec::new();
        let mut spans: Vec<(u32, u32)> = Vec::new();
        let mut active: Vec<(usize, PixelRect)> = Vec::new();
        let mut next_idx = 0usize;
        let mut scanned_rows = 0u64;

        while next_idx < pending.len() || !active.is_empty() {
            let py = if active.is_empty() {
                pending[next_idx].1.y0
            } else {
                // Step row-by-row through the current active band.
                // (This loop always advances `py` inside the inner loop below.)
                unreachable!("inner loop drains active or advances py")
            };
            let mut cur_y = py;
            loop {
                while next_idx < pending.len() && pending[next_idx].1.y0 <= cur_y {
                    active.push(pending[next_idx]);
                    next_idx += 1;
                }
                active.retain(|&(idx, r)| !hits[idx] && r.y1() > cur_y);
                if active.is_empty() {
                    break;
                }
                if (scanned_rows & 1023) == 0 && cancel.is_cancelled() {
                    return Err(MaskSweepAbort::Cancelled);
                }
                scanned_rows = scanned_rows.saturating_add(1);
                *edge_row_ops = edge_row_ops.saturating_add(per_row_ops);
                if *edge_row_ops > max_edge_row_ops {
                    return Err(MaskSweepAbort::ExceededComplexity);
                }

                let mut row_x0 = u32::MAX;
                let mut row_x1 = 0u32;
                for &(_, r) in &active {
                    row_x0 = row_x0.min(r.x0);
                    row_x1 = row_x1.max(r.x1());
                }
                self.row_covered_spans(
                    cur_y,
                    row_x0,
                    row_x1,
                    &mut ext_xs,
                    &mut hole_xs,
                    &mut spans,
                );
                if !spans.is_empty() {
                    for &(idx, r) in &active {
                        let rx0 = r.x0;
                        let rx1 = r.x1();
                        if spans.iter().any(|&(sx0, sx1)| sx0 < rx1 && sx1 > rx0) {
                            hits[idx] = true;
                        }
                    }
                    active.retain(|&(idx, _)| !hits[idx]);
                    if active.is_empty() {
                        break;
                    }
                }
                cur_y = cur_y.saturating_add(1);
            }
        }
        Ok(())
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
            self.row_covered_spans(py, x0, x1, &mut ext_xs, &mut hole_xs, &mut spans);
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

        let cancel = CancelToken::new();
        let mut ops = 0u64;
        assert_eq!(
            mask.count_covered_pixels_bounded(48, 10_000, &mut ops, &cancel),
            MaskedPixelCount::WithinLimit(48)
        );
        let mut ops_small = 0u64;
        assert!(matches!(
            mask.count_covered_pixels_bounded(47, 10_000, &mut ops_small, &cancel),
            MaskedPixelCount::ExceededLimit(n) if n > 47
        ));
        let mut ops_cap = 0u64;
        assert_eq!(
            mask.count_covered_pixels_bounded(100, 10, &mut ops_cap, &cancel),
            MaskedPixelCount::ExceededComplexity
        );
        cancel.cancel();
        let mut ops_cancel = 0u64;
        assert_eq!(
            mask.count_covered_pixels_bounded(100, 10_000, &mut ops_cancel, &cancel),
            MaskedPixelCount::Cancelled
        );

        // Hole-only interior rect has no covered pixels; exterior ring rect intersects.
        assert!(!mask.intersects_rect(PixelRect::new(3, 3, 4, 4)));
        assert!(mask.intersects_rect(PixelRect::new(1, 1, 2, 2)));
        assert!(!mask.intersects_rect(PixelRect::new(0, 0, 1, 1)));
    }

    #[test]
    fn diagonal_corridor_counts_exact_covered_pixels_and_prunes_empty_off_diagonal_chunks() {
        // 100x100 raster with a narrow diagonal strip from (2,2) to (98,98).
        let proj = Projection::from_epsg(32637).expect("UTM 37N");
        let affine = [10.0, 0.0, 500_000.0, 0.0, -10.0, 5_001_000.0];
        let frame = Frame::from_pixel_affine(proj, affine, 100, 100).expect("valid frame");
        let pt = |px: f64, py: f64| {
            let (lat, lon) = frame.geodetic(px / 100.0, py / 100.0);
            GeoPoint::new(lat, lon)
        };
        let geom = GeoJsonGeometry::Polygon(Polygon {
            exterior: Ring {
                points: vec![pt(0.0, 2.0), pt(2.0, 0.0), pt(100.0, 98.0), pt(98.0, 100.0)],
            },
            holes: Vec::new(),
        });
        let mask =
            ProjectedPolygonMask::from_geometry(&geom, &frame, 100, 100).expect("intersects");
        // Bbox is 100x100 = 10,000 px, but exact diagonal area is ~400 px.
        assert_eq!(
            u64::from(mask.bounds.width) * u64::from(mask.bounds.height),
            10_000
        );
        let cancel = CancelToken::new();
        let mut ops = 0u64;
        let MaskedPixelCount::WithinLimit(exact) =
            mask.count_covered_pixels_bounded(1_000, 100_000, &mut ops, &cancel)
        else {
            panic!("diagonal corridor must be well under 1,000 covered pixels");
        };
        assert!(
            exact > 200 && exact < 600,
            "unexpected diagonal pixel count {exact}"
        );

        // Off-diagonal corner chunks inside mask.bounds must NOT intersect.
        assert!(!mask.intersects_rect(PixelRect::new(0, 75, 25, 25)));
        assert!(!mask.intersects_rect(PixelRect::new(75, 0, 25, 25)));
        // On-diagonal chunks must intersect.
        assert!(mask.intersects_rect(PixelRect::new(0, 0, 25, 25)));
        assert!(mask.intersects_rect(PixelRect::new(50, 50, 25, 25)));

        // Single-pass batch sweep matches per-rect intersections and enforces ops budget.
        let tile_rects = [
            PixelRect::new(0, 0, 25, 25),
            PixelRect::new(75, 0, 25, 25),
            PixelRect::new(0, 75, 25, 25),
            PixelRect::new(50, 50, 25, 25),
        ];
        let mut hits = [false; 4];
        let mut sweep_ops = 0u64;
        mask.mark_intersecting_rects(&tile_rects, &mut hits, 100_000, &mut sweep_ops, &cancel)
            .expect("single-pass sweep succeeds");
        assert_eq!(hits, [true, false, false, true]);

        let mut tiny_ops = 0u64;
        let mut hits_abort = [false; 4];
        assert_eq!(
            mask.mark_intersecting_rects(&tile_rects, &mut hits_abort, 5, &mut tiny_ops, &cancel),
            Err(MaskSweepAbort::ExceededComplexity)
        );
    }
}
