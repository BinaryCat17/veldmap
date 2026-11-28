//! GeoJSON domain data structures, safety limits, and bounding-box helpers.

use serde_json::{Map, Value};
use thiserror::Error;

use crate::geo::footprint::{FootprintBounds, frame_visit};
use crate::geo::shapes::{GeoPoint, Polygon};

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
}

/// Resolve deterministic, collision-free identifiers for every feature in
/// `features`.
///
/// Precedence per feature: RFC 7946 top-level `Feature.id` → `properties.id`
/// (string or numeric) → `feature.name` → `feature_{index}`. When multiple
/// features share the same base identifier, subsequent occurrences receive a
/// deterministic `#<n>` suffix (avoiding collisions with any existing IDs).
pub fn resolve_feature_ids(features: &[GeoJsonFeature]) -> Vec<String> {
    use std::collections::{HashMap, HashSet};

    let raw: Vec<String> = features
        .iter()
        .enumerate()
        .map(|(i, f)| f.resolved_id(i))
        .collect();
    let mut totals: HashMap<String, usize> = HashMap::with_capacity(raw.len());
    for id in &raw {
        *totals.entry(id.clone()).or_insert(0) += 1;
    }
    let mut used: HashSet<String> = HashSet::with_capacity(raw.len());
    let mut seen: HashMap<String, usize> = HashMap::with_capacity(raw.len());
    let mut out = Vec::with_capacity(raw.len());
    for base in raw {
        if totals.get(base.as_str()).copied().unwrap_or(0) <= 1 && !used.contains(&base) {
            used.insert(base.clone());
            out.push(base);
            continue;
        }
        let occ = seen.entry(base.clone()).or_insert(0);
        *occ += 1;
        let mut candidate = if *occ == 1 && !used.contains(&base) {
            base.clone()
        } else {
            format!("{base}#{occ}")
        };
        while used.contains(&candidate) {
            *occ += 1;
            candidate = format!("{base}#{occ}");
        }
        used.insert(candidate.clone());
        out.push(candidate);
    }
    out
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

fn for_each_geometry_point(geom: &GeoJsonGeometry, mut visit: impl FnMut(GeoPoint)) {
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
