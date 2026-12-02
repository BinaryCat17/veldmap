//! Opaque read-only presentation handle projecting a loaded vector layer's
//! [`FeatureTable`] lazily into the virtual-scrolled Cadastral Parcel Attribute
//! Table without exposing `VectorManager` or `FeatureTable` to
//! presentation-only `crate::ui`.

use std::sync::Arc;

use veldmap_core::geo::{FeatureTable, FootprintBounds, GeoJsonGeometry, PlanarAreaWarning};

use super::{VectorLayerId, format_non_wgs84_crs_label};

/// Precomputed geodesic + planar areas for one feature row (computed off the UI
/// thread in `finalize_loaded_table` and refreshed on edit commits).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct FeatureAreaEntry {
    pub(super) geodesic_area_m2: Option<f64>,
    pub(super) planar_area_m2: Option<f64>,
    pub(super) planar_warning: Option<PlanarAreaWarning>,
}

/// Precompute geodesic and planar areas for every feature in `table`.
pub(super) fn compute_table_areas(table: &FeatureTable) -> Arc<[FeatureAreaEntry]> {
    (0..table.len())
        .map(|row_index| {
            let planar = table.feature_planar_area_m2(row_index);
            FeatureAreaEntry {
                geodesic_area_m2: table.feature_geodesic_area_m2(row_index),
                planar_area_m2: planar.map(|p| p.area_m2),
                planar_warning: planar.and_then(|p| p.warning),
            }
        })
        .collect::<Vec<_>>()
        .into()
}

/// One presentation-safe parcel / feature row projected lazily from
/// [`ParcelTableView`].
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ParcelTableRow {
    pub(crate) row_index: usize,
    pub(crate) feature_id: String,
    pub(crate) feature_name: Option<String>,
    pub(crate) geometry_kind: &'static str,
    pub(crate) geodesic_area_m2: Option<f64>,
    pub(crate) planar_area_m2: Option<f64>,
    pub(crate) planar_warning: Option<PlanarAreaWarning>,
    pub(crate) attributes: Vec<(String, String)>,
    pub(crate) bounds: Option<FootprintBounds>,
}

impl ParcelTableRow {
    /// Display title prioritizing `feature_name` over `feature_id`.
    pub(crate) fn display_title(&self) -> &str {
        self.feature_name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&self.feature_id)
    }

    #[cfg(test)]
    fn matches_filter(&self, needle_lower: &str, column_filter: Option<&str>) -> bool {
        if needle_lower.is_empty() {
            return true;
        }
        if let Some(col) = column_filter {
            return self
                .attributes
                .iter()
                .find(|(k, _)| k == col)
                .is_some_and(|(_, v)| contains_case_insensitive(v, needle_lower));
        }
        contains_case_insensitive(&self.feature_id, needle_lower)
            || self
                .feature_name
                .as_deref()
                .is_some_and(|n| contains_case_insensitive(n, needle_lower))
            || self
                .attributes
                .iter()
                .any(|(_, v)| contains_case_insensitive(v, needle_lower))
    }
}

/// Case-insensitive substring check where `needle_lower` is already lowercased;
/// uses an allocation-free ASCII scan when both strings are pure ASCII.
#[inline]
fn contains_case_insensitive(haystack: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if haystack.is_ascii() && needle_lower.is_ascii() {
        let h = haystack.as_bytes();
        let n = needle_lower.as_bytes();
        if n.len() > h.len() {
            return false;
        }
        return h.windows(n.len()).any(|w| {
            w.iter()
                .zip(n.iter())
                .all(|(&a, &b)| a.to_ascii_lowercase() == b)
        });
    }
    haystack.to_lowercase().contains(needle_lower)
}

/// Private backing store keeping [`FeatureTable`] strictly encapsulated inside
/// `crate::vectors` while allowing `crate::ui` to virtual-scroll 100k+ rows in
/// `O(visible_rows)` time.
#[derive(Clone, Debug)]
enum ParcelTableBacking {
    Live {
        table: Arc<FeatureTable>,
        areas: Arc<[FeatureAreaEntry]>,
    },
    #[cfg(test)]
    Static(Vec<ParcelTableRow>),
}

/// Opaque read-only Cadastral Parcel Attribute Table handle for one vector layer.
///
/// Constructed in `O(1)` via `Arc` sharing; projects individual
/// [`ParcelTableRow`] values lazily on demand for virtual scrolling and PNG KPI
/// snapshots without capping row count.
#[derive(Clone, Debug)]
pub(crate) struct ParcelTableView {
    pub(crate) layer_id: VectorLayerId,
    pub(crate) content_rev: u64,
    pub(crate) layer_name: String,
    pub(crate) source_crs_label: Option<String>,
    pub(crate) columns: Vec<String>,
    pub(crate) total_feature_count: usize,
    backing: ParcelTableBacking,
}

impl ParcelTableView {
    /// Construct an `O(1)` opaque [`ParcelTableView`] backed by `Arc<FeatureTable>`
    /// and precomputed per-feature areas.
    pub(super) fn from_live(
        layer_id: VectorLayerId,
        content_rev: u64,
        layer_name: &str,
        table: Arc<FeatureTable>,
        areas: Arc<[FeatureAreaEntry]>,
    ) -> Self {
        let crs = table.source_crs();
        let source_crs_label = format_non_wgs84_crs_label(crs);
        let columns: Vec<String> = table.schema().iter().map(|c| c.name.clone()).collect();
        let total_feature_count = table.len();
        Self {
            layer_id,
            content_rev,
            layer_name: layer_name.to_owned(),
            source_crs_label,
            columns,
            total_feature_count,
            backing: ParcelTableBacking::Live { table, areas },
        }
    }

    /// Construct a test-only static [`ParcelTableView`] without exposing
    /// [`FeatureTable`] to UI or export tests.
    #[cfg(test)]
    pub(crate) fn from_test_rows(
        layer_id: VectorLayerId,
        layer_name: String,
        source_crs_label: Option<String>,
        columns: Vec<String>,
        rows: Vec<ParcelTableRow>,
    ) -> Self {
        let total_feature_count = rows.len();
        Self {
            layer_id,
            content_rev: 1,
            layer_name,
            source_crs_label,
            columns,
            total_feature_count,
            backing: ParcelTableBacking::Static(rows),
        }
    }

    /// Project a single row lazily for virtualized rendering.
    pub(crate) fn row(&self, row_index: usize) -> Option<ParcelTableRow> {
        match &self.backing {
            ParcelTableBacking::Live { table, areas } => {
                if row_index >= table.len() {
                    return None;
                }
                let geom = table.geometry(row_index);
                let geometry_kind = geom.map_or("Null", GeoJsonGeometry::kind_label);
                let bounds = geom.and_then(GeoJsonGeometry::bounds);
                let feature_id = table
                    .feature_id(row_index)
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("feature_{row_index}"));
                let feature_name = table.feature_name(row_index).map(str::to_owned);
                let area = areas.get(row_index).copied().unwrap_or(FeatureAreaEntry {
                    geodesic_area_m2: None,
                    planar_area_m2: None,
                    planar_warning: None,
                });
                let attributes = table.formatted_row_attributes(row_index);
                Some(ParcelTableRow {
                    row_index,
                    feature_id,
                    feature_name,
                    geometry_kind,
                    geodesic_area_m2: area.geodesic_area_m2,
                    planar_area_m2: area.planar_area_m2,
                    planar_warning: area.planar_warning,
                    attributes,
                    bounds,
                })
            }
            #[cfg(test)]
            ParcelTableBacking::Static(rows) => rows.get(row_index).cloned(),
        }
    }

    /// Project at most `limit` leading rows (used by PNG KPI table export
    /// without materializing the entire dataset).
    pub(crate) fn take_rows(&self, limit: usize) -> Vec<ParcelTableRow> {
        let n = self.total_feature_count.min(limit);
        let mut out = Vec::with_capacity(n);
        for idx in 0..n {
            if let Some(r) = self.row(idx) {
                out.push(r);
            }
        }
        out
    }

    /// Return `true` if any feature has a computed planar CRS area.
    pub(crate) fn has_any_planar_area(&self) -> bool {
        match &self.backing {
            ParcelTableBacking::Live { areas, .. } => {
                areas.iter().any(|a| a.planar_area_m2.is_some())
            }
            #[cfg(test)]
            ParcelTableBacking::Static(rows) => rows.iter().any(|r| r.planar_area_m2.is_some()),
        }
    }

    /// Return matching `row_index` values for a non-empty lowercased search
    /// needle and optional exact column filter without cloning full
    /// [`ParcelTableRow`] records.
    pub(crate) fn filter_row_indices(
        &self,
        needle_lower: &str,
        column_filter: Option<&str>,
    ) -> Vec<usize> {
        if needle_lower.is_empty() {
            return (0..self.total_feature_count).collect();
        }
        match &self.backing {
            ParcelTableBacking::Live { table, .. } => {
                let n = table.len();
                let mut out = Vec::new();
                if let Some(col_name) = column_filter {
                    let Some(col) = table.column(col_name) else {
                        return out;
                    };
                    for row in 0..n {
                        let val = col.get(row);
                        if !val.is_null()
                            && contains_case_insensitive(&val.format_display(), needle_lower)
                        {
                            out.push(row);
                        }
                    }
                    return out;
                }

                let col_count = table.schema().len();
                for row in 0..n {
                    let id_match = table
                        .feature_id(row)
                        .is_some_and(|id| contains_case_insensitive(id, needle_lower));
                    if id_match {
                        out.push(row);
                        continue;
                    }
                    let name_match = table
                        .feature_name(row)
                        .is_some_and(|name| contains_case_insensitive(name, needle_lower));
                    if name_match {
                        out.push(row);
                        continue;
                    }
                    let mut attr_match = false;
                    for col_idx in 0..col_count {
                        if let Some(col) = table.column_by_index(col_idx) {
                            let val = col.get(row);
                            if !val.is_null()
                                && contains_case_insensitive(&val.format_display(), needle_lower)
                            {
                                attr_match = true;
                                break;
                            }
                        }
                    }
                    if attr_match {
                        out.push(row);
                    }
                }
                out
            }
            #[cfg(test)]
            ParcelTableBacking::Static(rows) => rows
                .iter()
                .enumerate()
                .filter_map(|(idx, r)| r.matches_filter(needle_lower, column_filter).then_some(idx))
                .collect(),
        }
    }
}
