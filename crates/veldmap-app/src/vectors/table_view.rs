//! Read-only presentation DTOs projecting a loaded vector layer's
//! [`FeatureTable`] into the Cadastral Parcel Attribute Table without exposing
//! `VectorManager` or `FeatureTable` to presentation-only `crate::ui`.

use veldmap_core::geo::{FeatureTable, FootprintBounds, GeoJsonGeometry, PlanarAreaWarning};

use super::{VectorLayerId, format_non_wgs84_crs_label};

/// Maximum rows projected into a single interactive Cadastral parcel table
/// snapshot so 100k+ datasets remain responsive until v1.0.x virtual scrolling.
pub(crate) const MAX_PARCEL_TABLE_ROWS: usize = 5_000;

/// One presentation-safe parcel / feature row inside [`ParcelTableSnapshot`].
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
    /// Display title prioritizing `feature_id` / `feature_name`.
    pub(crate) fn display_title(&self) -> &str {
        self.feature_name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&self.feature_id)
    }

    /// Return `true` when `needle_lower` matches the row's feature ID, name, or
    /// any attribute value (or strictly `column_filter` when specified).
    pub(crate) fn matches_filter(&self, needle_lower: &str, column_filter: Option<&str>) -> bool {
        if needle_lower.is_empty() {
            return true;
        }
        if let Some(col) = column_filter {
            return self
                .attributes
                .iter()
                .find(|(k, _)| k == col)
                .is_some_and(|(_, v)| v.to_lowercase().contains(needle_lower));
        }
        self.feature_id.to_lowercase().contains(needle_lower)
            || self
                .feature_name
                .as_deref()
                .is_some_and(|n| n.to_lowercase().contains(needle_lower))
            || self
                .attributes
                .iter()
                .any(|(_, v)| v.to_lowercase().contains(needle_lower))
    }
}

/// Read-only Cadastral Parcel Attribute Table snapshot for one vector layer.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ParcelTableSnapshot {
    pub(crate) layer_id: VectorLayerId,
    pub(crate) layer_name: String,
    pub(crate) source_crs_label: Option<String>,
    pub(crate) datum_warning: Option<String>,
    pub(crate) is_web_mercator: bool,
    pub(crate) columns: Vec<String>,
    pub(crate) rows: Vec<ParcelTableRow>,
    pub(crate) total_feature_count: usize,
    pub(crate) truncated: bool,
}

/// Project `table` into a plain presentation-safe [`ParcelTableSnapshot`].
pub(crate) fn build_parcel_table_snapshot(
    layer_id: VectorLayerId,
    layer_name: &str,
    table: &FeatureTable,
) -> ParcelTableSnapshot {
    let crs = table.source_crs();
    let source_crs_label = format_non_wgs84_crs_label(crs);
    let datum_warning = crs.datum_warning().map(|w| w.message());
    let is_web_mercator = crs.is_web_mercator();
    let columns: Vec<String> = table.schema().iter().map(|c| c.name.clone()).collect();
    let total_feature_count = table.len();
    let take_count = total_feature_count.min(MAX_PARCEL_TABLE_ROWS);
    let mut rows = Vec::with_capacity(take_count);

    for row_index in 0..take_count {
        let geom = table.geometry(row_index);
        let geometry_kind = geom.map_or("Null", GeoJsonGeometry::kind_label);
        let bounds = geom.and_then(GeoJsonGeometry::bounds);
        let feature_id = table
            .feature_id(row_index)
            .map(str::to_owned)
            .unwrap_or_else(|| format!("feature_{row_index}"));
        let feature_name = table.feature_name(row_index).map(str::to_owned);
        let geodesic_area_m2 = table.feature_geodesic_area_m2(row_index);
        let planar = table.feature_planar_area_m2(row_index);
        let attributes = table.formatted_row_attributes(row_index);
        rows.push(ParcelTableRow {
            row_index,
            feature_id,
            feature_name,
            geometry_kind,
            geodesic_area_m2,
            planar_area_m2: planar.map(|p| p.area_m2),
            planar_warning: planar.and_then(|p| p.warning),
            attributes,
            bounds,
        });
    }

    ParcelTableSnapshot {
        layer_id,
        layer_name: layer_name.to_owned(),
        source_crs_label,
        datum_warning,
        is_web_mercator,
        columns,
        rows,
        total_feature_count,
        truncated: total_feature_count > take_count,
    }
}
