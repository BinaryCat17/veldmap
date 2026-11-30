//! 3D unit-sphere antimeridian- and pole-safe `rstar` spatial index for
//! [`super::FeatureTable`].
//!
//! Mapping every WGS84 `(lat, lon)` coordinate onto the 3D unit sphere
//! `(cos φ cos λ, cos φ sin λ, sin φ)` eliminates `±180°` antimeridian wrap
//! discontinuities and polar singularities. To guarantee zero false negatives
//! on wide edges or large polygons, each geometry's 3D AABB includes:
//! - every vertex on the unit sphere,
//! - meridian/equator crossing points along every unwound edge,
//! - exact minor great-circle arc extrema (for polyline hit-testing), and
//! - any of the 6 cardinal unit-sphere axes `(±1,0,0)`, `(0,±1,0)`, `(0,0,±1)`
//!   contained inside a polygon.

use rstar::{AABB, RTree, RTreeObject};

use crate::geo::geodesy::{WGS84, unwind};
use crate::geo::geojson::GeoJsonGeometry;
use crate::geo::shapes::{GeoPoint, Polygon};

/// Conservative unit-sphere AABB padding to prevent floating-point boundary
/// misses on exact vertex or meridian queries.
const UNIT_AABB_EPS: f64 = 1e-7;

/// Single indexed feature entry inside [`FeatureSpatialIndex`].
#[derive(Clone, Copy, Debug, PartialEq)]
struct IndexedFeature {
    row: usize,
    envelope: AABB<[f64; 3]>,
}

impl RTreeObject for IndexedFeature {
    type Envelope = AABB<[f64; 3]>;

    fn envelope(&self) -> Self::Envelope {
        self.envelope
    }
}

/// 3D unit-sphere `rstar` R*-tree spatial index over a [`super::FeatureTable`].
#[derive(Clone, Debug)]
pub struct FeatureSpatialIndex {
    tree: RTree<IndexedFeature>,
}

impl Default for FeatureSpatialIndex {
    fn default() -> Self {
        Self { tree: RTree::new() }
    }
}

impl FeatureSpatialIndex {
    /// Bulk-load a 3D unit-sphere spatial index from feature geometries.
    pub fn bulk_load<'a>(
        geometries: impl IntoIterator<Item = (usize, &'a GeoJsonGeometry)>,
    ) -> Self {
        let mut entries = Vec::new();
        for (row, geom) in geometries {
            if let Some(envelope) = geometry_unit_sphere_aabb(geom) {
                entries.push(IndexedFeature { row, envelope });
            }
        }
        Self {
            tree: RTree::bulk_load(entries),
        }
    }

    /// Number of indexed (non-empty) geometries in this spatial index.
    pub fn len(&self) -> usize {
        self.tree.size()
    }

    /// Whether the spatial index contains zero geometries.
    pub fn is_empty(&self) -> bool {
        self.tree.size() == 0
    }

    /// Return candidate feature row indices whose 3D unit-sphere AABB intersects
    /// `pt` expanded by `tolerance_m` metres (conservatively using the WGS84
    /// equatorial meridional radius of curvature `a * (1 - e²)` so oblate
    /// curvature never causes misses).
    ///
    /// Returned indices are sorted in ascending order.
    pub fn query_point_candidates(&self, pt: GeoPoint, tolerance_m: f64) -> Vec<usize> {
        if !pt.is_finite() || self.tree.size() == 0 {
            return Vec::new();
        }
        let u = geo_to_unit_sphere(pt);
        // Minimum radius of curvature on WGS84 is the equatorial meridional radius
        // M(0) = a * (1 - e²) ≈ 6,335,439.33 m (< b ≈ 6,356,752.31 m).
        let min_curvature_radius_m = WGS84.semi_major_m * (1.0 - WGS84.eccentricity_sq());
        let delta = (tolerance_m.max(0.0) / min_curvature_radius_m).min(2.0) + UNIT_AABB_EPS * 4.0;
        let query = AABB::from_corners(
            [u[0] - delta, u[1] - delta, u[2] - delta],
            [u[0] + delta, u[1] + delta, u[2] + delta],
        );
        let mut rows: Vec<usize> = self
            .tree
            .locate_in_envelope_intersecting(query)
            .map(|entry| entry.row)
            .collect();
        rows.sort_unstable();
        rows
    }

    /// Return candidate feature row indices whose 3D unit-sphere AABB intersects
    /// the WGS84 latitude/longitude box `[min_lat..=max_lat] × [min_lon..=max_lon]`.
    ///
    /// Supports antimeridian-crossing boxes where `min_lon > max_lon`
    /// (interpreted as `[min_lon..=180] ∪ [-180..=max_lon]`).
    pub fn query_bbox_wgs84_candidates(
        &self,
        min_lat: f64,
        min_lon: f64,
        max_lat: f64,
        max_lon: f64,
    ) -> Vec<usize> {
        if !(min_lat.is_finite()
            && min_lon.is_finite()
            && max_lat.is_finite()
            && max_lon.is_finite())
            || self.tree.size() == 0
        {
            return Vec::new();
        }
        let lat_lo = min_lat.min(max_lat).clamp(-90.0, 90.0);
        let lat_hi = min_lat.max(max_lat).clamp(-90.0, 90.0);
        let query = lat_lon_box_unit_sphere_aabb(lat_lo, min_lon, lat_hi, max_lon);
        let mut rows: Vec<usize> = self
            .tree
            .locate_in_envelope_intersecting(query)
            .map(|entry| entry.row)
            .collect();
        rows.sort_unstable();
        rows
    }
}

/// Convert WGS84 `(lat_deg, lon_deg)` to a 3D unit-sphere vector `[x, y, z]`.
#[inline]
pub(super) fn geo_to_unit_sphere(pt: GeoPoint) -> [f64; 3] {
    let lat = pt.lat.to_radians();
    let lon = pt.lon.to_radians();
    let cos_lat = lat.cos();
    [cos_lat * lon.cos(), cos_lat * lon.sin(), lat.sin()]
}

#[derive(Clone, Copy, Debug)]
struct UnitAabbAcc {
    min: [f64; 3],
    max: [f64; 3],
    any: bool,
}

impl UnitAabbAcc {
    const fn new() -> Self {
        Self {
            min: [f64::INFINITY; 3],
            max: [f64::NEG_INFINITY; 3],
            any: false,
        }
    }

    #[inline]
    fn include_vec(&mut self, v: [f64; 3]) {
        if !(v[0].is_finite() && v[1].is_finite() && v[2].is_finite()) {
            return;
        }
        self.any = true;
        for (i, &val) in v.iter().enumerate() {
            self.min[i] = self.min[i].min(val);
            self.max[i] = self.max[i].max(val);
        }
    }

    #[inline]
    fn include_point(&mut self, pt: GeoPoint) {
        if pt.is_finite() {
            self.include_vec(geo_to_unit_sphere(pt));
        }
    }

    /// Include the exact 3D unit-sphere AABB of the geographic rectangle
    /// `[lat_lo..=lat_hi] × [lon_lo..=lon_hi]` (with `lat_lo <= lat_hi` and
    /// `lon_lo <= lon_hi`) in O(1) time and zero heap allocations.
    ///
    /// Because `x = cos(φ) cos(λ)`, `y = cos(φ) sin(λ)`, and `z = sin(φ)` are
    /// separable on `[-90°, 90°] × [lon_lo, lon_hi]` with `cos(φ) >= 0`, all
    /// extrema occur on the Cartesian product of latitude extrema
    /// (`{lat_lo, lat_hi, [0°]}`) and longitude extrema
    /// (`{lon_lo, lon_hi, [strict multiples of 90°]}`).
    fn include_lat_lon_box(&mut self, lat_lo: f64, lon_lo: f64, lat_hi: f64, lon_hi: f64) {
        let mut lats = [0.0; 3];
        let mut lat_len = 0usize;
        lats[lat_len] = lat_lo;
        lat_len += 1;
        if lat_hi != lat_lo {
            lats[lat_len] = lat_hi;
            lat_len += 1;
        }
        if lat_lo < 0.0 && lat_hi > 0.0 {
            lats[lat_len] = 0.0;
            lat_len += 1;
        }

        let mut lons = [0.0; 6];
        let mut lon_len = 0usize;
        let span = lon_hi - lon_lo;
        if !span.is_finite() || span >= 360.0 {
            lons[..4].copy_from_slice(&[0.0, 90.0, 180.0, 270.0]);
            lon_len = 4;
        } else {
            let base = lon_lo.rem_euclid(360.0);
            let end = base + span.max(0.0);
            lons[lon_len] = base;
            lon_len += 1;
            if end != base {
                lons[lon_len] = end;
                lon_len += 1;
            }
            // With `0 <= base < 360` and `end < base + 360 < 720`, at most 4
            // strict multiples of 90° can fall inside `(base, end)`.
            let k_start = (base / 90.0).floor() as i32 + 1;
            let k_end = (end / 90.0).ceil() as i32 - 1;
            for k in k_start..=k_end {
                let m = f64::from(k) * 90.0;
                if m > base && m < end && lon_len < lons.len() {
                    lons[lon_len] = m;
                    lon_len += 1;
                }
            }
        }

        for &lat in &lats[..lat_len] {
            for &lon in &lons[..lon_len] {
                self.include_point(GeoPoint::new(lat, lon));
            }
        }
    }

    /// Include all unit-sphere extrema along an edge between `a` and `b`
    /// (covering both unwound `(lat, lon)` linear segments used by
    /// point-in-polygon and minor great-circle arcs used by polyline hit-tests).
    fn include_edge(&mut self, a: GeoPoint, b: GeoPoint) {
        if !(a.is_finite() && b.is_finite()) {
            return;
        }
        let ua = geo_to_unit_sphere(a);
        let ub = geo_to_unit_sphere(b);
        self.include_vec(ua);
        self.include_vec(ub);

        // 1. Exact unit-sphere AABB of the unwound `(lat, lon)` edge rectangle
        //    so diagonal planar-in-(lat, lon) polygon edges (where `cos(φ) sin(λ)`
        //    peaks off-midpoint) can never bow outside the spatial index AABB.
        let lon_b = unwind(a.lon, b.lon);
        self.include_lat_lon_box(
            a.lat.min(b.lat),
            a.lon.min(lon_b),
            a.lat.max(b.lat),
            a.lon.max(lon_b),
        );

        // 2. Exact minor great-circle arc extrema for polyline hit-testing.
        let dot = (ua[0] * ub[0] + ua[1] * ub[1] + ua[2] * ub[2]).clamp(-1.0, 1.0);
        if dot > -0.999_999 && dot < 0.999_999_999 {
            let theta = dot.acos();
            let perp = [
                ub[0] - dot * ua[0],
                ub[1] - dot * ua[1],
                ub[2] - dot * ua[2],
            ];
            let perp_len = (perp[0] * perp[0] + perp[1] * perp[1] + perp[2] * perp[2]).sqrt();
            if perp_len > 1e-12 {
                let v = [perp[0] / perp_len, perp[1] / perp_len, perp[2] / perp_len];
                for k in 0..3 {
                    let mut t_star = v[k].atan2(ua[k]);
                    if t_star < 0.0 {
                        t_star += std::f64::consts::PI;
                    }
                    if t_star > 0.0 && t_star < theta {
                        let (s, c) = t_star.sin_cos();
                        self.include_vec([
                            c * ua[0] + s * v[0],
                            c * ua[1] + s * v[1],
                            c * ua[2] + s * v[2],
                        ]);
                    }
                }
            }
        }
    }

    fn include_ring_edges(&mut self, pts: &[GeoPoint]) {
        if pts.is_empty() {
            return;
        }
        if pts.len() == 1 {
            self.include_point(pts[0]);
            return;
        }
        for i in 0..pts.len() {
            self.include_edge(pts[i], pts[(i + 1) % pts.len()]);
        }
    }

    fn include_polygon_rings(&mut self, poly: &Polygon) {
        self.include_ring_edges(&poly.exterior.points);
        for hole in &poly.holes {
            self.include_ring_edges(&hole.points);
        }
    }

    fn include_cardinal_points(&mut self, geom: &GeoJsonGeometry) {
        // Any interior extremum of x, y, or z on S² can occur only at the 6
        // cardinal axis points (±1, 0, 0), (0, ±1, 0), (0, 0, ±1).
        const CARDINAL_POINTS: [(GeoPoint, [f64; 3]); 6] = [
            (GeoPoint::new(0.0, 0.0), [1.0, 0.0, 0.0]),
            (GeoPoint::new(0.0, 180.0), [-1.0, 0.0, 0.0]),
            (GeoPoint::new(0.0, 90.0), [0.0, 1.0, 0.0]),
            (GeoPoint::new(0.0, -90.0), [0.0, -1.0, 0.0]),
            (GeoPoint::new(90.0, 0.0), [0.0, 0.0, 1.0]),
            (GeoPoint::new(-90.0, 0.0), [0.0, 0.0, -1.0]),
        ];
        for (pt, vec) in CARDINAL_POINTS {
            if geom.contains_point(pt) {
                self.include_vec(vec);
            }
        }
    }

    fn finish(self) -> Option<AABB<[f64; 3]>> {
        self.any.then(|| {
            AABB::from_corners(
                [
                    (self.min[0] - UNIT_AABB_EPS).max(-1.0 - UNIT_AABB_EPS),
                    (self.min[1] - UNIT_AABB_EPS).max(-1.0 - UNIT_AABB_EPS),
                    (self.min[2] - UNIT_AABB_EPS).max(-1.0 - UNIT_AABB_EPS),
                ],
                [
                    (self.max[0] + UNIT_AABB_EPS).min(1.0 + UNIT_AABB_EPS),
                    (self.max[1] + UNIT_AABB_EPS).min(1.0 + UNIT_AABB_EPS),
                    (self.max[2] + UNIT_AABB_EPS).min(1.0 + UNIT_AABB_EPS),
                ],
            )
        })
    }
}

fn geometry_unit_sphere_aabb(geom: &GeoJsonGeometry) -> Option<AABB<[f64; 3]>> {
    let mut acc = UnitAabbAcc::new();
    match geom {
        GeoJsonGeometry::Point(p) => acc.include_point(*p),
        GeoJsonGeometry::MultiPoint(pts) => {
            for &p in pts {
                acc.include_point(p);
            }
        }
        GeoJsonGeometry::LineString(line) => {
            if line.len() == 1 {
                acc.include_point(line[0]);
            } else {
                for w in line.windows(2) {
                    acc.include_edge(w[0], w[1]);
                }
            }
        }
        GeoJsonGeometry::MultiLineString(lines) => {
            for line in lines {
                if line.len() == 1 {
                    acc.include_point(line[0]);
                } else {
                    for w in line.windows(2) {
                        acc.include_edge(w[0], w[1]);
                    }
                }
            }
        }
        GeoJsonGeometry::Polygon(poly) => {
            acc.include_polygon_rings(poly);
            acc.include_cardinal_points(geom);
        }
        GeoJsonGeometry::MultiPolygon(polys) => {
            for poly in polys {
                acc.include_polygon_rings(poly);
            }
            acc.include_cardinal_points(geom);
        }
    }
    acc.finish()
}

fn lat_lon_box_unit_sphere_aabb(
    lat_lo: f64,
    lon_lo: f64,
    lat_hi: f64,
    lon_hi: f64,
) -> AABB<[f64; 3]> {
    let mut acc = UnitAabbAcc::new();
    let (lo, hi) = if lon_hi < lon_lo {
        let wrapped = lon_hi + 360.0;
        if wrapped < lon_lo || !wrapped.is_finite() {
            (0.0, 360.0)
        } else {
            (lon_lo, wrapped)
        }
    } else {
        (lon_lo, lon_hi)
    };
    acc.include_lat_lon_box(lat_lo, lo, lat_hi, hi);
    acc.finish()
        .unwrap_or_else(|| AABB::from_corners([-1.0, -1.0, -1.0], [1.0, 1.0, 1.0]))
}
