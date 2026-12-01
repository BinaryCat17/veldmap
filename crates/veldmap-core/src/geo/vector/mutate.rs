//! Columnar [`FeatureTable`] mutation and spatial-index rebuild helpers
//! supporting lightweight non-topological boundary authoring.

use std::collections::{HashMap, HashSet};

use crate::geo::crs::CrsSpec;
use crate::geo::geojson::GeoJsonGeometry;

use super::spatial::FeatureSpatialIndex;
use super::table::{
    AttributeColumn, AttributeValue, ColumnSchema, FeatureTable, FeatureTableError,
};

impl AttributeColumn {
    /// Overwrite row `row` with `value`, coercing compatible types identically
    /// to [`Self::push`]. Returns `false` if `row` is out of bounds.
    pub fn set(&mut self, row: usize, value: AttributeValue) -> bool {
        if row >= self.len() {
            return false;
        }
        match self {
            Self::Bool(col) => {
                col[row] = match value {
                    AttributeValue::Bool(b) => Some(b),
                    AttributeValue::Int(i) => Some(i != 0),
                    AttributeValue::Text(s) => match s.trim().to_ascii_lowercase().as_str() {
                        "true" | "1" | "yes" | "t" => Some(true),
                        "false" | "0" | "no" | "f" => Some(false),
                        _ => None,
                    },
                    _ => None,
                };
            }
            Self::Int(col) => {
                col[row] = match value {
                    AttributeValue::Int(i) => Some(i),
                    AttributeValue::Bool(b) => Some(i64::from(b)),
                    AttributeValue::Float(f) if f.is_finite() && f.fract() == 0.0 => {
                        if f >= i64::MIN as f64 && f < i64::MAX as f64 {
                            Some(f as i64)
                        } else {
                            None
                        }
                    }
                    AttributeValue::Text(s) => s.trim().parse::<i64>().ok(),
                    _ => None,
                };
            }
            Self::Float(col) => {
                col[row] = match value {
                    AttributeValue::Float(f) => f.is_finite().then_some(f),
                    AttributeValue::Int(i) => Some(i as f64),
                    AttributeValue::Text(s) => {
                        s.trim().parse::<f64>().ok().filter(|f| f.is_finite())
                    }
                    _ => None,
                };
            }
            Self::Text(col) => {
                col[row] = match value {
                    AttributeValue::Null => None,
                    AttributeValue::Text(s)
                    | AttributeValue::Date(s)
                    | AttributeValue::DateTime(s) => Some(s),
                    other => Some(other.format_display()),
                };
            }
            Self::Date(col) => {
                col[row] = match value {
                    AttributeValue::Null => None,
                    AttributeValue::Date(s)
                    | AttributeValue::Text(s)
                    | AttributeValue::DateTime(s) => Some(s),
                    other => Some(other.format_display()),
                };
            }
            Self::DateTime(col) => {
                col[row] = match value {
                    AttributeValue::Null => None,
                    AttributeValue::DateTime(s)
                    | AttributeValue::Text(s)
                    | AttributeValue::Date(s) => Some(s),
                    other => Some(other.format_display()),
                };
            }
        }
        true
    }

    /// Remove row `row` from this column, shifting subsequent rows down by one.
    pub(super) fn remove_row(&mut self, row: usize) {
        match self {
            Self::Bool(v) => {
                v.remove(row);
            }
            Self::Int(v) => {
                v.remove(row);
            }
            Self::Float(v) => {
                v.remove(row);
            }
            Self::Text(v) | Self::Date(v) | Self::DateTime(v) => {
                v.remove(row);
            }
        }
    }

    /// Resize this column with `Null` values up to `len` entries.
    pub(super) fn fill_nulls(data_type: super::table::AttributeType, len: usize) -> Self {
        match data_type {
            super::table::AttributeType::Bool => Self::Bool(vec![None; len]),
            super::table::AttributeType::Int => Self::Int(vec![None; len]),
            super::table::AttributeType::Float => Self::Float(vec![None; len]),
            super::table::AttributeType::Text => Self::Text(vec![None; len]),
            super::table::AttributeType::Date => Self::Date(vec![None; len]),
            super::table::AttributeType::DateTime => Self::DateTime(vec![None; len]),
        }
    }
}

impl FeatureTable {
    /// Construct an empty [`FeatureTable`] with the given `source_crs`,
    /// optional logical `layer_name`, and validated `schema`.
    pub fn new_with_schema(
        source_crs: CrsSpec,
        layer_name: Option<String>,
        schema: Vec<ColumnSchema>,
    ) -> Result<Self, FeatureTableError> {
        let mut seen = HashSet::with_capacity(schema.len());
        for col in &schema {
            let trimmed = col.name.trim();
            if trimmed.is_empty() {
                return Err(FeatureTableError::EmptyColumnName);
            }
            if !seen.insert(col.name.clone()) {
                return Err(FeatureTableError::DuplicateColumn(col.name.clone()));
            }
        }
        let columns = schema
            .iter()
            .map(|c| AttributeColumn::with_capacity(c.data_type, 0))
            .collect();
        let column_index = schema
            .iter()
            .enumerate()
            .map(|(idx, c)| (c.name.clone(), idx))
            .collect();
        let cleaned_layer_name = layer_name.and_then(|s| {
            let t = s.trim();
            (!t.is_empty()).then(|| t.to_owned())
        });
        Ok(Self {
            source_crs,
            layer_name: cleaned_layer_name,
            schema,
            columns,
            column_index,
            geometries: Vec::new(),
            feature_ids: Vec::new(),
            names: Vec::new(),
            spatial_index: FeatureSpatialIndex::default(),
        })
    }

    /// Update the logical layer/table name (e.g., after `"Save As…"`).
    pub fn set_layer_name(&mut self, name: Option<String>) {
        self.layer_name = name.and_then(|s| {
            let t = s.trim();
            (!t.is_empty()).then(|| t.to_owned())
        });
    }

    /// Rebuild the 3D unit-sphere `rstar` spatial index from all current
    /// non-null geometries.
    pub fn rebuild_spatial_index(&mut self) {
        self.spatial_index = FeatureSpatialIndex::bulk_load(
            self.geometries
                .iter()
                .enumerate()
                .filter_map(|(row, geom)| geom.as_ref().map(|g| (row, g))),
        );
    }

    /// Replace the WGS84 geometry of `row` and rebuild the spatial index.
    pub fn set_geometry(
        &mut self,
        row: usize,
        geometry: Option<GeoJsonGeometry>,
    ) -> Result<(), FeatureTableError> {
        let len = self.len();
        let slot = self
            .geometries
            .get_mut(row)
            .ok_or(FeatureTableError::RowOutOfBounds { row, len })?;
        *slot = geometry;
        self.rebuild_spatial_index();
        Ok(())
    }

    /// Append a new feature row with optional `id`, `name`, `geometry`, and
    /// partial `attributes` (any schema columns omitted from `attributes` are
    /// filled with [`AttributeValue::Null`]), resolving a collision-free
    /// feature ID and rebuilding the spatial index. Returns the new row index.
    pub fn push_feature(
        &mut self,
        id: Option<String>,
        name: Option<String>,
        geometry: Option<GeoJsonGeometry>,
        attributes: &[(String, AttributeValue)],
    ) -> Result<usize, FeatureTableError> {
        let row = self.len();
        let mut attr_map: HashMap<&str, &AttributeValue> = HashMap::with_capacity(attributes.len());
        for (k, v) in attributes {
            if !self.column_index.contains_key(k.as_str()) {
                return Err(FeatureTableError::ColumnNotFound(k.clone()));
            }
            attr_map.insert(k.as_str(), v);
        }

        let cleaned_name = name.and_then(|s| {
            let t = s.trim();
            (!t.is_empty()).then(|| t.to_owned())
        });
        let desired_base = id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(cleaned_name.as_deref())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("feature_{}", row + 1));
        let unique_id = self.allocate_unique_feature_id(&desired_base);

        self.geometries.push(geometry);
        self.feature_ids.push(unique_id);
        self.names.push(cleaned_name);
        for (col_schema, col) in self.schema.iter().zip(self.columns.iter_mut()) {
            let val = attr_map
                .get(col_schema.name.as_str())
                .map_or(AttributeValue::Null, |v| (*v).clone());
            col.push(val);
        }
        self.rebuild_spatial_index();
        Ok(row)
    }

    /// Delete feature `row` across geometries, IDs, names, and all attribute
    /// columns, rebuilding the spatial index.
    pub fn remove_feature(&mut self, row: usize) -> Result<(), FeatureTableError> {
        let len = self.len();
        if row >= len {
            return Err(FeatureTableError::RowOutOfBounds { row, len });
        }
        self.geometries.remove(row);
        self.feature_ids.remove(row);
        self.names.remove(row);
        for col in &mut self.columns {
            col.remove_row(row);
        }
        self.rebuild_spatial_index();
        Ok(())
    }

    /// Update the display name for `row`. If the table also has a `"name"`
    /// text column, callers may keep them synchronized via [`Self::set_attribute`].
    pub fn set_feature_name(
        &mut self,
        row: usize,
        name: Option<String>,
    ) -> Result<(), FeatureTableError> {
        let len = self.len();
        let slot = self
            .names
            .get_mut(row)
            .ok_or(FeatureTableError::RowOutOfBounds { row, len })?;
        *slot = name.and_then(|s| {
            let t = s.trim();
            (!t.is_empty()).then(|| t.to_owned())
        });
        Ok(())
    }

    /// Update the attribute value at `(row, column_name)`.
    pub fn set_attribute(
        &mut self,
        row: usize,
        column_name: &str,
        value: AttributeValue,
    ) -> Result<(), FeatureTableError> {
        let len = self.len();
        if row >= len {
            return Err(FeatureTableError::RowOutOfBounds { row, len });
        }
        let col_idx = self
            .column_index
            .get(column_name)
            .copied()
            .ok_or_else(|| FeatureTableError::ColumnNotFound(column_name.to_owned()))?;
        let _ = self.columns[col_idx].set(row, value);
        Ok(())
    }

    /// Append a new column to the table schema, initializing all existing rows
    /// to [`AttributeValue::Null`].
    pub fn add_column(&mut self, schema: ColumnSchema) -> Result<(), FeatureTableError> {
        let trimmed = schema.name.trim();
        if trimmed.is_empty() {
            return Err(FeatureTableError::EmptyColumnName);
        }
        let cleaned = ColumnSchema::new(trimmed.to_owned(), schema.data_type);
        if self
            .schema
            .iter()
            .any(|c| c.name.eq_ignore_ascii_case(&cleaned.name))
        {
            return Err(FeatureTableError::DuplicateColumn(cleaned.name));
        }
        let idx = self.schema.len();
        self.columns
            .push(AttributeColumn::fill_nulls(cleaned.data_type, self.len()));
        self.column_index.insert(cleaned.name.clone(), idx);
        self.schema.push(cleaned);
        Ok(())
    }

    fn allocate_unique_feature_id(&self, base: &str) -> String {
        if !self.feature_ids.iter().any(|id| id == base) {
            return base.to_owned();
        }
        let mut suffix = 2usize;
        loop {
            let candidate = format!("{base}_{suffix}");
            if !self.feature_ids.iter().any(|id| id == &candidate) {
                return candidate;
            }
            suffix += 1;
        }
    }
}
