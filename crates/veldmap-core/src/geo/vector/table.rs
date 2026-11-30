//! Typed [`AttributeValue`], columnar [`AttributeColumn`], [`AttributeFilter`],
//! and spatially indexed [`FeatureTable`] bridging GeoJSON, GeoPackage, and
//! Shapefile datasets.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::{Map, Value};
use thiserror::Error;

use crate::geo::crs::CrsSpec;
use crate::geo::footprint::{FootprintBounds, frame_visit};
use crate::geo::geodesic::{
    PlanarPolygonMeasurement, geodesic_geometry_area_m2, planar_geometry_area_m2,
};
use crate::geo::geojson::{
    GeoJsonFeature, GeoJsonFeatureCollection, GeoJsonGeometry, resolve_feature_ids,
};
use crate::geo::shapes::GeoPoint;

use super::spatial::FeatureSpatialIndex;

const MAX_DISPLAY_CHARS: usize = 200;

/// Errors produced when building or mutating a [`FeatureTable`].
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum FeatureTableError {
    #[error("row value count ({got}) does not match schema column count ({expected})")]
    ColumnCountMismatch { expected: usize, got: usize },
    #[error("duplicate column name in feature table schema: '{0}'")]
    DuplicateColumn(String),
}

/// Column data type in a [`FeatureTable`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AttributeType {
    Bool,
    Int,
    Float,
    Text,
    /// ISO-8601 calendar date (`YYYY-MM-DD`).
    Date,
    /// ISO-8601 timestamp (`YYYY-MM-DDTHH:MM:SSZ` or offset).
    DateTime,
}

/// Typed scalar attribute value bridging GeoJSON `serde_json::Value`, GeoPackage
/// SQLite values, and Shapefile dBASE fields without leaking `serde_json` outside
/// `veldmap-core`.
#[derive(Clone, Debug, PartialEq)]
pub enum AttributeValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
    /// ISO-8601 calendar date (`YYYY-MM-DD`).
    Date(String),
    /// ISO-8601 timestamp (`YYYY-MM-DDTHH:MM:SSZ` or offset).
    DateTime(String),
}

impl AttributeValue {
    /// Return `true` if this value is [`Self::Null`].
    pub const fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    /// Extract a boolean value if this is [`Self::Bool`].
    pub const fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    /// Extract an integer value if this is [`Self::Int`].
    pub const fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int(i) => Some(*i),
            _ => None,
        }
    }

    /// Extract a finite floating-point number (widening [`Self::Int`] to `f64`).
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Float(f) => f.is_finite().then_some(*f),
            Self::Int(i) => Some(*i as f64),
            _ => None,
        }
    }

    /// Extract a string slice for [`Self::Text`], [`Self::Date`], or
    /// [`Self::DateTime`].
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Text(s) | Self::Date(s) | Self::DateTime(s) => Some(s.as_str()),
            _ => None,
        }
    }

    /// Format this value concisely for UI tables and Click-to-Inspect popovers,
    /// truncating very long strings at 200 Unicode scalar values.
    pub fn format_display(&self) -> String {
        let raw = match self {
            Self::Null => "null".to_owned(),
            Self::Bool(b) => b.to_string(),
            Self::Int(i) => i.to_string(),
            Self::Float(f) => f.to_string(),
            Self::Text(s) | Self::Date(s) | Self::DateTime(s) => s.clone(),
        };
        if raw.chars().count() > MAX_DISPLAY_CHARS {
            let mut truncated: String = raw.chars().take(MAX_DISPLAY_CHARS - 1).collect();
            truncated.push('…');
            truncated
        } else {
            raw
        }
    }

    /// Convert a `serde_json::Value` (such as a GeoJSON property) into a typed
    /// [`AttributeValue`].
    pub fn from_json_value(v: &Value) -> Self {
        match v {
            Value::Null => Self::Null,
            Value::Bool(b) => Self::Bool(*b),
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    Self::Int(i)
                } else if let Some(u) = n.as_u64() {
                    i64::try_from(u).map_or(Self::Float(u as f64), Self::Int)
                } else if let Some(f) = n.as_f64().filter(|f| f.is_finite()) {
                    Self::Float(f)
                } else {
                    Self::Null
                }
            }
            Value::String(s) => Self::Text(s.clone()),
            Value::Array(_) | Value::Object(_) => {
                Self::Text(serde_json::to_string(v).unwrap_or_else(|_| "<object>".to_owned()))
            }
        }
    }

    /// Convert this [`AttributeValue`] back into a `serde_json::Value` for
    /// GeoJSON export/interoperability.
    pub fn to_json_value(&self) -> Value {
        match self {
            Self::Null => Value::Null,
            Self::Bool(b) => Value::Bool(*b),
            Self::Int(i) => Value::from(*i),
            Self::Float(f) => {
                if f.is_finite() {
                    Value::from(*f)
                } else {
                    Value::Null
                }
            }
            Self::Text(s) | Self::Date(s) | Self::DateTime(s) => Value::String(s.clone()),
        }
    }
}

/// Column definition inside a [`FeatureTable`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnSchema {
    pub name: String,
    pub data_type: AttributeType,
}

impl ColumnSchema {
    /// Construct a new column schema entry.
    pub fn new(name: impl Into<String>, data_type: AttributeType) -> Self {
        Self {
            name: name.into(),
            data_type,
        }
    }
}

/// Typed columnar attribute storage for one column across all rows of a
/// [`FeatureTable`].
#[derive(Clone, Debug, PartialEq)]
pub enum AttributeColumn {
    Bool(Vec<Option<bool>>),
    Int(Vec<Option<i64>>),
    Float(Vec<Option<f64>>),
    Text(Vec<Option<String>>),
    Date(Vec<Option<String>>),
    DateTime(Vec<Option<String>>),
}

impl AttributeColumn {
    /// Allocate an empty column of `data_type` with reserved `capacity`.
    pub fn with_capacity(data_type: AttributeType, capacity: usize) -> Self {
        match data_type {
            AttributeType::Bool => Self::Bool(Vec::with_capacity(capacity)),
            AttributeType::Int => Self::Int(Vec::with_capacity(capacity)),
            AttributeType::Float => Self::Float(Vec::with_capacity(capacity)),
            AttributeType::Text => Self::Text(Vec::with_capacity(capacity)),
            AttributeType::Date => Self::Date(Vec::with_capacity(capacity)),
            AttributeType::DateTime => Self::DateTime(Vec::with_capacity(capacity)),
        }
    }

    /// Declared [`AttributeType`] of this column.
    pub const fn data_type(&self) -> AttributeType {
        match self {
            Self::Bool(_) => AttributeType::Bool,
            Self::Int(_) => AttributeType::Int,
            Self::Float(_) => AttributeType::Float,
            Self::Text(_) => AttributeType::Text,
            Self::Date(_) => AttributeType::Date,
            Self::DateTime(_) => AttributeType::DateTime,
        }
    }

    /// Number of rows stored in this column.
    pub fn len(&self) -> usize {
        match self {
            Self::Bool(v) => v.len(),
            Self::Int(v) => v.len(),
            Self::Float(v) => v.len(),
            Self::Text(v) | Self::Date(v) | Self::DateTime(v) => v.len(),
        }
    }

    /// Whether this column has zero rows.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Retrieve row `row` as a typed [`AttributeValue`].
    pub fn get(&self, row: usize) -> AttributeValue {
        match self {
            Self::Bool(v) => v
                .get(row)
                .copied()
                .flatten()
                .map_or(AttributeValue::Null, AttributeValue::Bool),
            Self::Int(v) => v
                .get(row)
                .copied()
                .flatten()
                .map_or(AttributeValue::Null, AttributeValue::Int),
            Self::Float(v) => v
                .get(row)
                .copied()
                .flatten()
                .map_or(AttributeValue::Null, AttributeValue::Float),
            Self::Text(v) => v
                .get(row)
                .and_then(Clone::clone)
                .map_or(AttributeValue::Null, AttributeValue::Text),
            Self::Date(v) => v
                .get(row)
                .and_then(Clone::clone)
                .map_or(AttributeValue::Null, AttributeValue::Date),
            Self::DateTime(v) => v
                .get(row)
                .and_then(Clone::clone)
                .map_or(AttributeValue::Null, AttributeValue::DateTime),
        }
    }

    /// Append one [`AttributeValue`], coercing compatible types cleanly (e.g.
    /// `Int` → `Float`, any non-null scalar → `Text`).
    pub fn push(&mut self, value: AttributeValue) {
        match self {
            Self::Bool(col) => {
                let parsed = match value {
                    AttributeValue::Bool(b) => Some(b),
                    AttributeValue::Int(i) => Some(i != 0),
                    _ => None,
                };
                col.push(parsed);
            }
            Self::Int(col) => {
                let parsed = match value {
                    AttributeValue::Int(i) => Some(i),
                    AttributeValue::Bool(b) => Some(i64::from(b)),
                    AttributeValue::Float(f) if f.is_finite() && f.fract() == 0.0 => {
                        if f >= i64::MIN as f64 && f <= i64::MAX as f64 {
                            Some(f as i64)
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                col.push(parsed);
            }
            Self::Float(col) => {
                let parsed = match value {
                    AttributeValue::Float(f) => f.is_finite().then_some(f),
                    AttributeValue::Int(i) => Some(i as f64),
                    _ => None,
                };
                col.push(parsed);
            }
            Self::Text(col) => {
                let parsed = match value {
                    AttributeValue::Null => None,
                    AttributeValue::Text(s)
                    | AttributeValue::Date(s)
                    | AttributeValue::DateTime(s) => Some(s),
                    other => Some(other.format_display()),
                };
                col.push(parsed);
            }
            Self::Date(col) => {
                let parsed = match value {
                    AttributeValue::Null => None,
                    AttributeValue::Date(s)
                    | AttributeValue::Text(s)
                    | AttributeValue::DateTime(s) => Some(s),
                    other => Some(other.format_display()),
                };
                col.push(parsed);
            }
            Self::DateTime(col) => {
                let parsed = match value {
                    AttributeValue::Null => None,
                    AttributeValue::DateTime(s)
                    | AttributeValue::Text(s)
                    | AttributeValue::Date(s) => Some(s),
                    other => Some(other.format_display()),
                };
                col.push(parsed);
            }
        }
    }

    /// Return `(min, max)` across all finite numeric entries in an `Int` or
    /// `Float` column, or `None` for non-numeric or all-null columns.
    pub fn numeric_min_max(&self) -> Option<(f64, f64)> {
        let mut lo = f64::INFINITY;
        let mut hi = f64::NEG_INFINITY;
        match self {
            Self::Int(v) => {
                for &val in v.iter().flatten() {
                    let f = val as f64;
                    lo = lo.min(f);
                    hi = hi.max(f);
                }
            }
            Self::Float(v) => {
                for &val in v.iter().flatten() {
                    if val.is_finite() {
                        lo = lo.min(val);
                        hi = hi.max(val);
                    }
                }
            }
            _ => return None,
        }
        (lo.is_finite() && hi.is_finite()).then_some((lo, hi))
    }
}

/// Composable predicate for filtering rows in a [`FeatureTable`].
#[derive(Clone, Debug, PartialEq)]
pub enum AttributeFilter {
    /// Exact value match (numeric `Int`/`Float` compare numerically when finite).
    Equals {
        column: String,
        value: AttributeValue,
    },
    /// Case-insensitive substring match against a column's display/string value.
    ContainsIgnoreCase { column: String, needle: String },
    /// Inclusive numeric range (`min <= x <= max`) on an `Int` or `Float` column.
    Range {
        column: String,
        min: Option<f64>,
        max: Option<f64>,
    },
    /// Match rows where `column` is null.
    IsNull { column: String },
    /// Match rows where `column` is non-null.
    IsNotNull { column: String },
    /// Logical conjunction (empty `And` matches all rows).
    And(Vec<AttributeFilter>),
    /// Logical disjunction (empty `Or` matches zero rows).
    Or(Vec<AttributeFilter>),
}

/// Incremental builder for constructing a spatially indexed [`FeatureTable`]
/// with validated column alignment and collision-free feature IDs.
#[derive(Clone, Debug)]
pub struct FeatureTableBuilder {
    source_crs: CrsSpec,
    layer_name: Option<String>,
    schema: Vec<ColumnSchema>,
    columns: Vec<AttributeColumn>,
    geometries: Vec<Option<GeoJsonGeometry>>,
    raw_ids: Vec<Option<String>>,
    names: Vec<Option<String>>,
}

impl FeatureTableBuilder {
    /// Start building a [`FeatureTable`] with the given source CRS and column
    /// schema. Rejects duplicate column names.
    pub fn new(source_crs: CrsSpec, schema: Vec<ColumnSchema>) -> Result<Self, FeatureTableError> {
        let mut seen = HashSet::with_capacity(schema.len());
        for col in &schema {
            if !seen.insert(col.name.clone()) {
                return Err(FeatureTableError::DuplicateColumn(col.name.clone()));
            }
        }
        let columns = schema
            .iter()
            .map(|c| AttributeColumn::with_capacity(c.data_type, 0))
            .collect();
        Ok(Self {
            source_crs,
            layer_name: None,
            schema,
            columns,
            geometries: Vec::new(),
            raw_ids: Vec::new(),
            names: Vec::new(),
        })
    }

    /// Attach a logical layer/table name (e.g., GeoPackage table name or
    /// Shapefile stem).
    pub fn with_layer_name(mut self, name: impl Into<String>) -> Self {
        let s = name.into();
        let trimmed = s.trim();
        self.layer_name = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        self
    }

    /// Append one feature row. `values.len()` must equal the schema column count.
    pub fn push_row(
        &mut self,
        id: Option<String>,
        name: Option<String>,
        geometry: Option<GeoJsonGeometry>,
        values: Vec<AttributeValue>,
    ) -> Result<(), FeatureTableError> {
        if values.len() != self.columns.len() {
            return Err(FeatureTableError::ColumnCountMismatch {
                expected: self.columns.len(),
                got: values.len(),
            });
        }
        self.raw_ids.push(id);
        self.names.push(name);
        self.geometries.push(geometry);
        for (col, val) in self.columns.iter_mut().zip(values) {
            col.push(val);
        }
        Ok(())
    }

    /// Finalize collision-free feature IDs and bulk-load the 3D unit-sphere
    /// `rstar` spatial index.
    pub fn finish(self) -> FeatureTable {
        let feature_ids = resolve_unique_ids(&self.raw_ids, &self.names);
        let column_index = self
            .schema
            .iter()
            .enumerate()
            .map(|(idx, col)| (col.name.clone(), idx))
            .collect();
        let spatial_index = FeatureSpatialIndex::bulk_load(
            self.geometries
                .iter()
                .enumerate()
                .filter_map(|(row, geom)| geom.as_ref().map(|g| (row, g))),
        );
        FeatureTable {
            source_crs: self.source_crs,
            layer_name: self.layer_name,
            schema: self.schema,
            columns: self.columns,
            column_index,
            geometries: self.geometries,
            feature_ids,
            names: self.names,
            spatial_index,
        }
    }
}

/// Columnar vector feature table storing WGS84 geometries, typed attribute
/// columns, source CRS metadata (for planar area & datum warnings), and a
/// 3D unit-sphere antimeridian-safe `rstar` spatial index.
#[derive(Clone, Debug)]
pub struct FeatureTable {
    source_crs: CrsSpec,
    layer_name: Option<String>,
    schema: Vec<ColumnSchema>,
    columns: Vec<AttributeColumn>,
    column_index: HashMap<String, usize>,
    geometries: Vec<Option<GeoJsonGeometry>>,
    feature_ids: Vec<String>,
    names: Vec<Option<String>>,
    spatial_index: FeatureSpatialIndex,
}

impl FeatureTable {
    /// Construct an empty WGS84 [`FeatureTable`].
    pub fn empty() -> Self {
        Self {
            source_crs: CrsSpec::wgs84(),
            layer_name: None,
            schema: Vec::new(),
            columns: Vec::new(),
            column_index: HashMap::new(),
            geometries: Vec::new(),
            feature_ids: Vec::new(),
            names: Vec::new(),
            spatial_index: FeatureSpatialIndex::default(),
        }
    }

    /// Build a columnar [`FeatureTable`] from a parsed
    /// [`GeoJsonFeatureCollection`], inferring column types across all features
    /// in deterministic key-sorted order and bulk-loading the `rstar` spatial
    /// index.
    pub fn from_geojson(collection: &GeoJsonFeatureCollection) -> Self {
        let mut inferred: BTreeMap<String, Option<AttributeType>> = BTreeMap::new();
        for feat in &collection.features {
            for (k, v) in feat.raw_properties() {
                let val_type = infer_json_type(v);
                inferred
                    .entry(k.clone())
                    .and_modify(|existing| *existing = merge_inferred_type(*existing, val_type))
                    .or_insert(val_type);
            }
        }
        let schema: Vec<ColumnSchema> = inferred
            .into_iter()
            .map(|(name, ty)| ColumnSchema::new(name, ty.unwrap_or(AttributeType::Text)))
            .collect();
        let row_count = collection.features.len();
        let mut columns: Vec<AttributeColumn> = schema
            .iter()
            .map(|c| AttributeColumn::with_capacity(c.data_type, row_count))
            .collect();
        let column_index: HashMap<String, usize> = schema
            .iter()
            .enumerate()
            .map(|(idx, c)| (c.name.clone(), idx))
            .collect();

        let feature_ids = resolve_feature_ids(&collection.features);
        let mut geometries = Vec::with_capacity(row_count);
        let mut names = Vec::with_capacity(row_count);

        for feat in &collection.features {
            geometries.push(Some(feat.geometry.clone()));
            names.push(feat.name.clone());
            let props = feat.raw_properties();
            for (col_schema, col) in schema.iter().zip(columns.iter_mut()) {
                let val = props
                    .get(&col_schema.name)
                    .map_or(AttributeValue::Null, AttributeValue::from_json_value);
                col.push(val);
            }
        }

        let spatial_index = FeatureSpatialIndex::bulk_load(
            geometries
                .iter()
                .enumerate()
                .filter_map(|(row, geom)| geom.as_ref().map(|g| (row, g))),
        );

        Self {
            source_crs: CrsSpec::wgs84(),
            layer_name: None,
            schema,
            columns,
            column_index,
            geometries,
            feature_ids,
            names,
            spatial_index,
        }
    }

    /// Convert rows with non-null geometries back into a
    /// [`GeoJsonFeatureCollection`] (preserving feature IDs, names, and typed
    /// attributes as JSON properties).
    pub fn to_geojson(&self) -> GeoJsonFeatureCollection {
        let mut features = Vec::with_capacity(self.geometries.len());
        for row in 0..self.len() {
            let Some(geom) = self.geometries[row].as_ref() else {
                continue;
            };
            let mut props = Map::with_capacity(self.schema.len());
            for (col_schema, col) in self.schema.iter().zip(&self.columns) {
                let val = col.get(row);
                if !val.is_null() {
                    props.insert(col_schema.name.clone(), val.to_json_value());
                }
            }
            features.push(GeoJsonFeature::from_parts(
                Some(self.feature_ids[row].clone()),
                self.names[row].clone(),
                props,
                geom.clone(),
            ));
        }
        GeoJsonFeatureCollection { features }
    }

    /// Total number of feature rows (including rows with null geometry).
    pub fn len(&self) -> usize {
        self.geometries.len()
    }

    /// Return `true` when this table has zero rows.
    pub fn is_empty(&self) -> bool {
        self.geometries.is_empty()
    }

    /// Original coordinate reference system of the source dataset.
    pub fn source_crs(&self) -> &CrsSpec {
        &self.source_crs
    }

    /// Optional logical layer/table name (e.g., GeoPackage table name).
    pub fn layer_name(&self) -> Option<&str> {
        self.layer_name.as_deref()
    }

    /// Column definitions in schema order.
    pub fn schema(&self) -> &[ColumnSchema] {
        &self.schema
    }

    /// Look up a column's positional index by exact name.
    pub fn column_index(&self, name: &str) -> Option<usize> {
        self.column_index.get(name).copied()
    }

    /// Borrow a column by exact name.
    pub fn column(&self, name: &str) -> Option<&AttributeColumn> {
        self.column_index(name)
            .and_then(|idx| self.columns.get(idx))
    }

    /// Borrow a column by positional index.
    pub fn column_by_index(&self, index: usize) -> Option<&AttributeColumn> {
        self.columns.get(index)
    }

    /// Borrow a feature's WGS84 geometry (if non-null).
    pub fn geometry(&self, row: usize) -> Option<&GeoJsonGeometry> {
        self.geometries.get(row).and_then(Option::as_ref)
    }

    /// Borrow the slice of optional WGS84 geometries aligned by row index.
    pub fn geometries(&self) -> &[Option<GeoJsonGeometry>] {
        &self.geometries
    }

    /// Collision-free feature identifier for `row`.
    pub fn feature_id(&self, row: usize) -> Option<&str> {
        self.feature_ids.get(row).map(String::as_str)
    }

    /// All collision-free feature identifiers aligned by row index.
    pub fn feature_ids(&self) -> &[String] {
        &self.feature_ids
    }

    /// Optional display name for `row`.
    pub fn feature_name(&self, row: usize) -> Option<&str> {
        self.names.get(row).and_then(Option::as_deref)
    }

    /// Read attribute `(row, column_name)`. Returns `None` if `row` or
    /// `column_name` does not exist.
    pub fn attribute(&self, row: usize, column_name: &str) -> Option<AttributeValue> {
        if row >= self.len() {
            return None;
        }
        self.column(column_name).map(|col| col.get(row))
    }

    /// Return all non-null `(column_name, formatted_display_value)` pairs for
    /// `row` in schema order.
    pub fn formatted_row_attributes(&self, row: usize) -> Vec<(String, String)> {
        if row >= self.len() {
            return Vec::new();
        }
        self.schema
            .iter()
            .zip(&self.columns)
            .filter_map(|(s, col)| {
                let v = col.get(row);
                (!v.is_null()).then(|| (s.name.clone(), v.format_display()))
            })
            .collect()
    }

    /// Spherical framing bounds across all finite vertices of all non-null
    /// geometries in this table.
    pub fn bounds(&self) -> Option<FootprintBounds> {
        frame_visit(|emit| {
            for geom in self.geometries.iter().flatten() {
                visit_geometry_points(geom, |p| emit(p.lat, p.lon));
            }
        })
    }

    /// Borrow the underlying 3D unit-sphere `rstar` spatial index.
    pub fn spatial_index(&self) -> &FeatureSpatialIndex {
        &self.spatial_index
    }

    /// Instant spatial hit-test backed by the 3D unit-sphere `rstar` index and
    /// verified with exact [`GeoJsonGeometry::hit_test`].
    ///
    /// Returns matching row indices in ascending order.
    pub fn hit_test(&self, pt: GeoPoint, tolerance_m: f64) -> Vec<usize> {
        let candidates = self.spatial_index.query_point_candidates(pt, tolerance_m);
        candidates
            .into_iter()
            .filter(|&row| {
                self.geometries
                    .get(row)
                    .and_then(Option::as_ref)
                    .is_some_and(|g| g.hit_test(pt, tolerance_m))
            })
            .collect()
    }

    /// Return the first matching feature row index at `pt` within `tolerance_m`.
    pub fn hit_test_first(&self, pt: GeoPoint, tolerance_m: f64) -> Option<usize> {
        self.spatial_index
            .query_point_candidates(pt, tolerance_m)
            .into_iter()
            .find(|&row| {
                self.geometries
                    .get(row)
                    .and_then(Option::as_ref)
                    .is_some_and(|g| g.hit_test(pt, tolerance_m))
            })
    }

    /// Return candidate row indices intersecting the WGS84 bounding box
    /// `[min_lat..=max_lat] × [min_lon..=max_lon]` (supports antimeridian boxes
    /// where `min_lon > max_lon`).
    pub fn query_bbox_wgs84(
        &self,
        min_lat: f64,
        min_lon: f64,
        max_lat: f64,
        max_lon: f64,
    ) -> Vec<usize> {
        self.spatial_index
            .query_bbox_wgs84_candidates(min_lat, min_lon, max_lat, max_lon)
    }

    /// Case-insensitive substring search across feature IDs, names, and all
    /// attribute columns, returning up to `limit` matching row indices (ranking
    /// exact/prefix ID & name matches ahead of substring attribute matches).
    pub fn search_text(&self, query: &str, limit: usize) -> Vec<usize> {
        let trimmed = query.trim();
        if trimmed.is_empty() || limit == 0 {
            return Vec::new();
        }
        let needle = trimmed.to_lowercase();
        let mut ranked: Vec<(u8, usize)> = Vec::new();
        for row in 0..self.len() {
            let mut best_rank: Option<u8> = None;
            let id_lower = self.feature_ids[row].to_lowercase();
            if id_lower == needle {
                best_rank = Some(0);
            } else if id_lower.starts_with(&needle) {
                best_rank = Some(1);
            } else if id_lower.contains(&needle) {
                best_rank = Some(3);
            }

            if best_rank.is_none_or(|r| r > 0)
                && let Some(name) = self.names[row].as_deref()
            {
                let name_lower = name.to_lowercase();
                let r = if name_lower == needle {
                    Some(0)
                } else if name_lower.starts_with(&needle) {
                    Some(2)
                } else if name_lower.contains(&needle) {
                    Some(4)
                } else {
                    None
                };
                if let Some(nr) = r {
                    best_rank = Some(best_rank.map_or(nr, |cur| cur.min(nr)));
                }
            }

            if best_rank.is_none() {
                for col in &self.columns {
                    let v = col.get(row);
                    if !v.is_null() && v.format_display().to_lowercase().contains(&needle) {
                        best_rank = Some(5);
                        break;
                    }
                }
            }

            if let Some(rank) = best_rank {
                ranked.push((rank, row));
            }
        }
        ranked.sort_by_key(|&(rank, row)| (rank, row));
        ranked.into_iter().take(limit).map(|(_, row)| row).collect()
    }

    /// Evaluate a structured [`AttributeFilter`] across all rows and return
    /// matching row indices in ascending order.
    pub fn filter(&self, predicate: &AttributeFilter) -> Vec<usize> {
        (0..self.len())
            .filter(|&row| self.row_matches(row, predicate))
            .collect()
    }

    fn row_matches(&self, row: usize, predicate: &AttributeFilter) -> bool {
        match predicate {
            AttributeFilter::Equals { column, value } => {
                let Some(actual) = self.attribute(row, column) else {
                    return false;
                };
                if actual == *value {
                    return true;
                }
                match (actual.as_f64(), value.as_f64()) {
                    (Some(a), Some(b)) => (a - b).abs() <= 1e-12 * a.abs().max(b.abs()).max(1.0),
                    _ => false,
                }
            }
            AttributeFilter::ContainsIgnoreCase { column, needle } => {
                let Some(actual) = self.attribute(row, column) else {
                    return false;
                };
                if actual.is_null() {
                    return false;
                }
                actual
                    .format_display()
                    .to_lowercase()
                    .contains(&needle.to_lowercase())
            }
            AttributeFilter::Range { column, min, max } => {
                let Some(val) = self.attribute(row, column).and_then(|v| v.as_f64()) else {
                    return false;
                };
                min.is_none_or(|lo| val >= lo) && max.is_none_or(|hi| val <= hi)
            }
            AttributeFilter::IsNull { column } => {
                self.attribute(row, column).is_some_and(|v| v.is_null())
            }
            AttributeFilter::IsNotNull { column } => {
                self.attribute(row, column).is_some_and(|v| !v.is_null())
            }
            AttributeFilter::And(preds) => preds.iter().all(|p| self.row_matches(row, p)),
            AttributeFilter::Or(preds) => preds.iter().any(|p| self.row_matches(row, p)),
        }
    }

    /// Exact WGS84 Karney geodesic area in square metres for `row`, or `None`
    /// if the row has no areal geometry.
    pub fn feature_geodesic_area_m2(&self, row: usize) -> Option<f64> {
        geodesic_geometry_area_m2(self.geometry(row)?)
    }

    /// Planar (source-CRS shoelace) area and perimeter for `row` using this
    /// table's [`Self::source_crs`], or `None` for geographic CRSs or non-areal
    /// geometries.
    pub fn feature_planar_area_m2(&self, row: usize) -> Option<PlanarPolygonMeasurement> {
        planar_geometry_area_m2(self.geometry(row)?, &self.source_crs)
    }
}

fn infer_json_type(v: &Value) -> Option<AttributeType> {
    match v {
        Value::Null => None,
        Value::Bool(_) => Some(AttributeType::Bool),
        Value::Number(n) => {
            if n.is_i64() || n.as_u64().and_then(|u| i64::try_from(u).ok()).is_some() {
                Some(AttributeType::Int)
            } else {
                Some(AttributeType::Float)
            }
        }
        Value::String(_) | Value::Array(_) | Value::Object(_) => Some(AttributeType::Text),
    }
}

fn merge_inferred_type(
    current: Option<AttributeType>,
    next: Option<AttributeType>,
) -> Option<AttributeType> {
    match (current, next) {
        (None, other) | (other, None) => other,
        (Some(a), Some(b)) if a == b => Some(a),
        (Some(AttributeType::Int), Some(AttributeType::Float))
        | (Some(AttributeType::Float), Some(AttributeType::Int)) => Some(AttributeType::Float),
        _ => Some(AttributeType::Text),
    }
}

fn resolve_unique_ids(raw_ids: &[Option<String>], names: &[Option<String>]) -> Vec<String> {
    let raw: Vec<String> = raw_ids
        .iter()
        .zip(names)
        .enumerate()
        .map(|(i, (id, name))| {
            if let Some(s) = id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                return s.to_owned();
            }
            if let Some(s) = name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                return s.to_owned();
            }
            format!("feature_{i}")
        })
        .collect();
    let raw_set: HashSet<&str> = raw.iter().map(String::as_str).collect();
    let mut used: HashSet<String> = HashSet::with_capacity(raw.len());
    let mut seen: HashMap<&str, usize> = HashMap::with_capacity(raw.len());
    let mut out = Vec::with_capacity(raw.len());
    for base in &raw {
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

fn visit_geometry_points(geom: &GeoJsonGeometry, mut visit: impl FnMut(GeoPoint)) {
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
