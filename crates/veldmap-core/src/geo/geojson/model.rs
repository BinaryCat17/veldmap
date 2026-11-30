//! GeoJSON domain data structures, safety limits, and bounding-box helpers.

use serde_json::{Map, Value};
use thiserror::Error;

use crate::geo::footprint::{FootprintBounds, frame_visit};
use crate::geo::shapes::{GeoPoint, Polygon};
use crate::geo::vector::AttributeValue;

/// Hard safety cap on input GeoJSON byte length (`64 MiB`) enforced before
/// JSON DOM allocation.
pub const MAX_GEOJSON_BYTES: usize = 64 * 1024 * 1024;

/// Errors produced when parsing GeoJSON documents.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum GeoJsonError {
    #[error("invalid JSON syntax: {0}")]
    Json(String),
    #[error("invalid GeoJSON structure: {0}")]
    Structure(String),
    #[error("GeoJSON exceeds safety limit: {0}")]
    LimitExceeded(String),
}

/// Supported GeoJSON geometries (WGS84 `[lon, lat]`).
#[derive(Clone, Debug, PartialEq)]
pub enum GeoJsonGeometry {
    Point(GeoPoint),
    MultiPoint(Vec<GeoPoint>),
    LineString(Vec<GeoPoint>),
    MultiLineString(Vec<Vec<GeoPoint>>),
    Polygon(Polygon),
    MultiPolygon(Vec<Polygon>),
}

impl GeoJsonGeometry {
    /// Spherical framing circle enclosing all vertices in this geometry.
    pub fn bounds(&self) -> Option<FootprintBounds> {
        frame_visit(|emit| {
            for_each_geometry_point(self, |p| emit(p.lat, p.lon));
        })
    }

    /// Axis-aligned WGS84 bounding box `[min_lon, min_lat, max_lon, max_lat]`
    /// across all finite vertices in this geometry.
    pub fn bbox(&self) -> Option<[f64; 4]> {
        let mut acc = BboxAccumulator::new();
        acc.extend_geometry(self);
        acc.finish()
    }

    /// Human-readable GeoJSON geometry type label (`"Point"`, `"Polygon"`, etc.).
    pub const fn kind_label(&self) -> &'static str {
        match self {
            Self::Point(_) => "Point",
            Self::MultiPoint(_) => "MultiPoint",
            Self::LineString(_) => "LineString",
            Self::MultiLineString(_) => "MultiLineString",
            Self::Polygon(_) => "Polygon",
            Self::MultiPolygon(_) => "MultiPolygon",
        }
    }

    /// Return `true` if `pt` lies inside a `Polygon` or `MultiPolygon`
    /// geometry (subtracting interior holes and handling antimeridian rings).
    pub fn contains_point(&self, pt: GeoPoint) -> bool {
        match self {
            Self::Polygon(p) => point_in_geo_polygon(p, pt),
            Self::MultiPolygon(ps) => ps.iter().any(|p| point_in_geo_polygon(p, pt)),
            _ => false,
        }
    }

    /// Return `true` if `pt` hits this geometry:
    /// - `Polygon` / `MultiPolygon`: point-in-polygon (hole-aware).
    /// - `Point` / `MultiPoint`: ECEF surface distance `<= tolerance_m`.
    /// - `LineString` / `MultiLineString`: closest segment distance `<= tolerance_m`.
    pub fn hit_test(&self, pt: GeoPoint, tolerance_m: f64) -> bool {
        if !pt.is_finite() {
            return false;
        }
        let tol = tolerance_m.max(0.0);
        let tol_sq = tol * tol;
        match self {
            Self::Polygon(_) | Self::MultiPolygon(_) => self.contains_point(pt),
            Self::Point(p) => ecef_dist_sq_m(pt, *p) <= tol_sq,
            Self::MultiPoint(pts) => pts.iter().any(|&p| ecef_dist_sq_m(pt, p) <= tol_sq),
            Self::LineString(line) => hit_test_polyline(line, pt, tol_sq),
            Self::MultiLineString(lines) => lines.iter().any(|l| hit_test_polyline(l, pt, tol_sq)),
        }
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
    if n < 3 || !pt.is_finite() {
        return false;
    }
    let mut unwound: Vec<(f64, f64)> = Vec::with_capacity(n);
    let mut prev_lon = ring[0].lon;
    let mut min_lon = f64::INFINITY;
    let mut max_lon = f64::NEG_INFINITY;
    for &v in ring {
        if !v.is_finite() {
            return false;
        }
        let lon = if unwound.is_empty() {
            v.lon
        } else {
            crate::geo::geodesy::unwind(prev_lon, v.lon)
        };
        prev_lon = lon;
        min_lon = min_lon.min(lon);
        max_lon = max_lon.max(lon);
        unwound.push((v.lat, lon));
    }
    let mid_lon = 0.5 * (min_lon + max_lon);
    let pt_lon = crate::geo::geodesy::unwind(mid_lon, pt.lon);

    let mut inside = false;
    for i in 0..n {
        let (a_lat, a_lon) = unwound[i];
        let (b_lat, b_lon) = unwound[(i + 1) % n];
        if (a_lat <= pt.lat && b_lat > pt.lat) || (b_lat <= pt.lat && a_lat > pt.lat) {
            let x = a_lon + (pt.lat - a_lat) * (b_lon - a_lon) / (b_lat - a_lat);
            if pt_lon < x {
                inside = !inside;
            }
        }
    }
    inside
}

fn geo_to_ecef(pt: GeoPoint) -> glam::DVec3 {
    crate::geo::geodesy::WGS84.to_ecef(crate::geo::geodesy::Geodetic {
        lat_deg: pt.lat,
        lon_deg: pt.lon,
        height_m: 0.0,
    })
}

fn ecef_dist_sq_m(a: GeoPoint, b: GeoPoint) -> f64 {
    if !a.is_finite() || !b.is_finite() {
        return f64::INFINITY;
    }
    (geo_to_ecef(a) - geo_to_ecef(b)).length_squared()
}

fn hit_test_polyline(line: &[GeoPoint], pt: GeoPoint, tol_sq: f64) -> bool {
    if line.is_empty() {
        return false;
    }
    if line.len() == 1 {
        return ecef_dist_sq_m(pt, line[0]) <= tol_sq;
    }
    let p = geo_to_ecef(pt);
    let p_len = p.length();
    if p_len <= 0.0 {
        return false;
    }
    let up = p / p_len;
    for seg in line.windows(2) {
        if !seg[0].is_finite() || !seg[1].is_finite() {
            continue;
        }
        let a = geo_to_ecef(seg[0]);
        let b = geo_to_ecef(seg[1]);
        let ua = a.normalize_or_zero();
        let ub = b.normalize_or_zero();
        // Exact minor great-circle arc projection in the plane spanned by (ua, ub),
        // avoiding subterranean ECEF chord sag on long segments while staying
        // antipode-safe.
        let n = ua.cross(ub);
        let n_len_sq = n.length_squared();
        if n_len_sq > 1e-24 {
            let n_hat = n / n_len_sq.sqrt();
            let ta = n_hat.cross(ua);
            let tb = ub.cross(n_hat);
            if up.dot(ta) > 0.0 && up.dot(tb) > 0.0 {
                let q = up - n_hat * up.dot(n_hat);
                let q_len_sq = q.length_squared();
                if q_len_sq > 1e-24 {
                    let closest_dir = q / q_len_sq.sqrt();
                    if (closest_dir * p_len - p).length_squared() <= tol_sq {
                        return true;
                    }
                    continue;
                }
            }
        }
        if (p - a).length_squared() <= tol_sq || (p - b).length_squared() <= tol_sq {
            return true;
        }
    }
    false
}

/// A single parsed GeoJSON feature.
#[derive(Clone, Debug, PartialEq)]
pub struct GeoJsonFeature {
    /// Optional RFC 7946 top-level `Feature.id` (normalized from JSON string
    /// or number to a trimmed string).
    pub id: Option<String>,
    pub name: Option<String>,
    pub(super) properties: Map<String, Value>,
    pub geometry: GeoJsonGeometry,
}

impl GeoJsonFeature {
    /// Construct a feature with an optional name, empty properties, and `geometry`.
    pub fn new(name: Option<String>, geometry: GeoJsonGeometry) -> Self {
        Self {
            id: None,
            name,
            properties: Map::new(),
            geometry,
        }
    }

    /// Attach an RFC 7946 top-level feature identifier (chainable).
    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        let trimmed = id.into();
        let trimmed = trimmed.trim();
        self.id = (!trimmed.is_empty()).then(|| trimmed.to_string());
        self
    }

    /// Insert a string property on this feature (chainable).
    pub fn with_string_prop(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.properties
            .insert(key.into(), Value::String(value.into()));
        self
    }

    /// Insert a numeric (`f64`) property on this feature (chainable; non-finite
    /// values serialize as JSON `null`).
    pub fn with_f64_prop(mut self, key: impl Into<String>, value: f64) -> Self {
        self.properties.insert(key.into(), Value::from(value));
        self
    }

    /// Extract a stringified identifier from `properties.id` / `properties.ID`
    /// / `properties.Id` (accepting both strings and finite numbers).
    pub fn property_id(&self) -> Option<String> {
        extract_property_id(&self.properties)
    }

    /// Resolve a deterministic base identifier for this feature:
    /// RFC 7946 top-level `Feature.id` → `properties.id` (string or numeric) →
    /// `name` → `feature_{index}`.
    pub fn resolved_id(&self, index: usize) -> String {
        if let Some(id) = self.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            return id.to_string();
        }
        if let Some(prop_id) = self.property_id() {
            return prop_id;
        }
        if let Some(name) = self
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return name.to_string();
        }
        format!("feature_{index}")
    }

    /// Return this feature's GeoJSON `properties` formatted as deterministic,
    /// key-sorted `(key, display_value)` pairs without exposing `serde_json`
    /// outside `veldmap-core`.
    pub fn formatted_properties(&self) -> Vec<(String, String)> {
        let mut pairs: Vec<(String, String)> = self
            .properties
            .iter()
            .map(|(k, v)| (k.clone(), format_json_property_value(v)))
            .collect();
        pairs.sort_by(|a, b| a.0.cmp(&b.0));
        pairs
    }

    /// Return this feature's GeoJSON `properties` converted into typed
    /// [`AttributeValue`] entries in deterministic key-sorted order without
    /// exposing `serde_json` outside `veldmap-core`.
    pub fn properties_as_attributes(&self) -> Vec<(String, AttributeValue)> {
        let mut pairs: Vec<(String, AttributeValue)> = self
            .properties
            .iter()
            .map(|(k, v)| (k.clone(), AttributeValue::from_json_value(v)))
            .collect();
        pairs.sort_by(|a, b| a.0.cmp(&b.0));
        pairs
    }

    /// Insert a typed [`AttributeValue`] property on this feature (chainable).
    pub fn with_attribute(mut self, key: impl Into<String>, value: &AttributeValue) -> Self {
        self.properties.insert(key.into(), value.to_json_value());
        self
    }

    /// Internal constructor used by [`crate::geo::FeatureTable::to_geojson`].
    pub(in crate::geo) fn from_parts(
        id: Option<String>,
        name: Option<String>,
        properties: Map<String, Value>,
        geometry: GeoJsonGeometry,
    ) -> Self {
        Self {
            id,
            name,
            properties,
            geometry,
        }
    }

    /// Internal read-only view of raw JSON properties for
    /// [`crate::geo::FeatureTable::from_geojson`].
    pub(in crate::geo) fn raw_properties(&self) -> &Map<String, Value> {
        &self.properties
    }
}

fn format_json_property_value(v: &Value) -> String {
    const MAX_VALUE_CHARS: usize = 200;
    let raw = match v {
        Value::Null => "null".to_owned(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        Value::Array(_) | Value::Object(_) => {
            serde_json::to_string(v).unwrap_or_else(|_| "<object>".to_owned())
        }
    };
    if raw.chars().count() > MAX_VALUE_CHARS {
        let mut truncated: String = raw.chars().take(MAX_VALUE_CHARS - 1).collect();
        truncated.push('…');
        truncated
    } else {
        raw
    }
}

/// Deduplicate a slice of base identifiers by appending deterministic `#<n>`
/// suffixes to colliding entries without clobbering any explicit raw ID.
pub(in crate::geo) fn deduplicate_ids(raw: &[String]) -> Vec<String> {
    use std::collections::{HashMap, HashSet};

    // Reserve every explicit raw ID so generated `#<n>` suffixes never clobber
    // a later feature's explicit ID (e.g. `["a", "a", "a#2"]` -> `["a", "a#3", "a#2"]`).
    let raw_set: HashSet<&str> = raw.iter().map(String::as_str).collect();
    let mut used: HashSet<String> = HashSet::with_capacity(raw.len());
    let mut seen: HashMap<&str, usize> = HashMap::with_capacity(raw.len());
    let mut out = Vec::with_capacity(raw.len());
    for base in raw {
        if !used.contains(base.as_str()) {
            used.insert(base.clone());
            out.push(base.clone());
            continue;
        }
        let occ = seen.entry(base.as_str()).or_insert(1);
        let candidate = loop {
            *occ += 1;
            let cand = format!("{base}#{occ}");
            if !used.contains(&cand) && !raw_set.contains(cand.as_str()) {
                break cand;
            }
        };
        used.insert(candidate.clone());
        out.push(candidate);
    }
    out
}

/// Resolve deterministic, collision-free identifiers for every feature in
/// `features`.
///
/// Precedence per feature: RFC 7946 top-level `Feature.id` → `properties.id`
/// (string or numeric) → `feature.name` → `feature_{index}`. When multiple
/// features share the same base identifier, subsequent occurrences receive a
/// deterministic `#<n>` suffix (avoiding collisions with any existing IDs).
pub fn resolve_feature_ids(features: &[GeoJsonFeature]) -> Vec<String> {
    let raw: Vec<String> = features
        .iter()
        .enumerate()
        .map(|(i, f)| f.resolved_id(i))
        .collect();
    deduplicate_ids(&raw)
}

/// Parsed collection of GeoJSON features.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GeoJsonFeatureCollection {
    pub features: Vec<GeoJsonFeature>,
}

impl GeoJsonFeatureCollection {
    /// Spherical framing circle enclosing all geometries in the collection.
    pub fn bounds(&self) -> Option<FootprintBounds> {
        frame_visit(|emit| {
            for feature in &self.features {
                for_each_geometry_point(&feature.geometry, |p| emit(p.lat, p.lon));
            }
        })
    }
}

struct BboxAccumulator {
    min_lon: f64,
    min_lat: f64,
    max_lon: f64,
    max_lat: f64,
}

impl BboxAccumulator {
    const fn new() -> Self {
        Self {
            min_lon: f64::INFINITY,
            min_lat: f64::INFINITY,
            max_lon: f64::NEG_INFINITY,
            max_lat: f64::NEG_INFINITY,
        }
    }

    fn extend_geometry(&mut self, geom: &GeoJsonGeometry) {
        for_each_geometry_point(geom, |p| {
            if !p.is_finite() {
                return;
            }
            self.min_lon = self.min_lon.min(p.lon);
            self.min_lat = self.min_lat.min(p.lat);
            self.max_lon = self.max_lon.max(p.lon);
            self.max_lat = self.max_lat.max(p.lat);
        });
    }

    fn finish(self) -> Option<[f64; 4]> {
        (self.min_lon.is_finite() && self.min_lat.is_finite()).then_some([
            self.min_lon,
            self.min_lat,
            self.max_lon,
            self.max_lat,
        ])
    }
}

pub(in crate::geo) fn for_each_geometry_point(
    geom: &GeoJsonGeometry,
    mut visit: impl FnMut(GeoPoint),
) {
    match geom {
        GeoJsonGeometry::Point(p) => visit(*p),
        GeoJsonGeometry::MultiPoint(pts) | GeoJsonGeometry::LineString(pts) => {
            for &p in pts {
                visit(p);
            }
        }
        GeoJsonGeometry::MultiLineString(lines) => {
            for line in lines {
                for &p in line {
                    visit(p);
                }
            }
        }
        GeoJsonGeometry::Polygon(poly) => {
            for &p in &poly.exterior.points {
                visit(p);
            }
        }
        GeoJsonGeometry::MultiPolygon(polys) => {
            for poly in polys {
                for &p in &poly.exterior.points {
                    visit(p);
                }
            }
        }
    }
}

pub(super) fn json_value_as_id_string(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

pub(super) fn extract_property_id(props: &Map<String, Value>) -> Option<String> {
    for key in ["id", "ID", "Id"] {
        if let Some(id) = props.get(key).and_then(json_value_as_id_string) {
            return Some(id);
        }
    }
    None
}

pub(super) fn extract_feature_name(props: &Map<String, Value>) -> Option<String> {
    for key in ["name", "NAME", "Name", "title", "label"] {
        if let Some(s) = props.get(key).and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    extract_property_id(props)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geo::Ring;

    #[test]
    fn formatted_properties_sorts_keys_and_truncates_long_values() {
        let long_str = "a".repeat(250);
        let feat = GeoJsonFeature::new(
            Some("Parcel".to_owned()),
            GeoJsonGeometry::Point(GeoPoint::new(47.0, 39.0)),
        )
        .with_string_prop("zeta", long_str)
        .with_f64_prop("area_ha", 12.5)
        .with_string_prop("alpha", "wheat");

        let props = feat.formatted_properties();
        assert_eq!(props.len(), 3);
        assert_eq!(props[0], ("alpha".to_owned(), "wheat".to_owned()));
        assert_eq!(props[1], ("area_ha".to_owned(), "12.5".to_owned()));
        assert_eq!(props[2].0, "zeta");
        assert!(props[2].1.ends_with('…'));
        assert_eq!(props[2].1.chars().count(), 200);
    }

    #[test]
    fn hit_test_covers_polygon_with_hole_point_and_linestring() {
        let poly = GeoJsonGeometry::Polygon(Polygon {
            exterior: Ring {
                points: vec![
                    GeoPoint::new(47.0, 39.0),
                    GeoPoint::new(47.0, 39.2),
                    GeoPoint::new(47.2, 39.2),
                    GeoPoint::new(47.2, 39.0),
                ],
            },
            holes: vec![Ring {
                points: vec![
                    GeoPoint::new(47.05, 39.05),
                    GeoPoint::new(47.05, 39.15),
                    GeoPoint::new(47.15, 39.15),
                    GeoPoint::new(47.15, 39.05),
                ],
            }],
        });
        assert!(poly.hit_test(GeoPoint::new(47.02, 39.02), 10.0));
        assert!(!poly.hit_test(GeoPoint::new(47.10, 39.10), 10.0));

        let line = GeoJsonGeometry::LineString(vec![
            GeoPoint::new(47.0, 39.0),
            GeoPoint::new(47.0, 39.01),
        ]);
        assert!(line.hit_test(GeoPoint::new(47.0001, 39.005), 50.0));
        assert!(!line.hit_test(GeoPoint::new(47.01, 39.005), 50.0));

        let pt = GeoJsonGeometry::Point(GeoPoint::new(47.0, 39.0));
        assert!(pt.hit_test(GeoPoint::new(47.0001, 39.0), 50.0));
        assert!(!pt.hit_test(GeoPoint::new(47.01, 39.0), 50.0));
    }
}
