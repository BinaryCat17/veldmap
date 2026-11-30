//! Off-UI-thread unified local vector file loader supporting GeoJSON
//! (`.geojson` / `.json`), OGC GeoPackage (`.gpkg`), and read-only ESRI
//! Shapefile (`.shp`) into [`FeatureTable`], [`VectorMesh`], and precomputed
//! label anchors.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use veldmap_core::geo::{
    DEFAULT_VECTOR_MAX_CHORD_DEG, FeatureTable, GeoJsonFeatureCollection, GeoJsonGeometry,
    MAX_GEOJSON_BYTES, VectorMesh, parse_geojson,
};
use veldmap_storage::{
    GpkgReadOptions, ShapefileReadOptions, read_gpkg, read_regular_file_utf8_limited,
    read_shapefile,
};

use super::labels::{FeatureLabelAnchor, compute_table_label_anchors};

/// Source format of a loaded vector layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VectorFormatKind {
    GeoJson,
    GeoPackage,
    Shapefile,
    DrawnAoi,
}

impl VectorFormatKind {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::GeoJson => "GeoJSON",
            Self::GeoPackage => "GeoPackage",
            Self::Shapefile => "Shapefile",
            Self::DrawnAoi => "Drawn AOI (session only)",
        }
    }
}

/// Check whether `path` has a GeoJSON extension (`.geojson` or `.json`).
#[cfg(test)]
pub(crate) fn is_geojson_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("geojson") || e.eq_ignore_ascii_case("json"))
}

/// Check whether `path` has a supported local vector extension
/// (`.geojson`, `.json`, `.gpkg`, or `.shp`).
///
/// Callers should check [`crate::storage::project::is_project_path`] before
/// `is_vector_path` so `.veldmap.json` files are routed as projects.
pub(crate) fn is_vector_path(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        e.eq_ignore_ascii_case("geojson")
            || e.eq_ignore_ascii_case("json")
            || e.eq_ignore_ascii_case("gpkg")
            || e.eq_ignore_ascii_case("shp")
    })
}

fn detect_format(path: &Path) -> VectorFormatKind {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("gpkg") => VectorFormatKind::GeoPackage,
        Some("shp") => VectorFormatKind::Shapefile,
        _ => VectorFormatKind::GeoJson,
    }
}

/// Pre-parsed and CPU-tessellated vector dataset produced strictly off the UI
/// thread, retaining [`FeatureTable`] (with its 3D unit-sphere `rstar` spatial
/// index and source CRS), [`GeoJsonFeatureCollection`] bridge (for AOI zonal
/// statistics & STAC AOI), tessellated [`VectorMesh`], and label anchors.
pub(super) struct LoadedVectorData {
    pub(super) path: PathBuf,
    pub(super) format: VectorFormatKind,
    pub(super) feature_count: usize,
    pub(super) polygon_count: usize,
    pub(super) table: Arc<FeatureTable>,
    pub(super) collection: Arc<GeoJsonFeatureCollection>,
    pub(super) label_anchors: Vec<Option<FeatureLabelAnchor>>,
    pub(super) mesh: Arc<VectorMesh>,
}

/// Build [`LoadedVectorData`] from an already-constructed [`FeatureTable`]
/// (shared across `.geojson`, `.gpkg`, `.shp`, and unit test fixtures).
pub(super) fn finalize_loaded_table(
    path: PathBuf,
    format: VectorFormatKind,
    table: FeatureTable,
    existing_collection: Option<GeoJsonFeatureCollection>,
) -> Result<LoadedVectorData, String> {
    let feature_count = table.len();
    let polygon_count = table
        .geometries()
        .iter()
        .flatten()
        .filter(|g| {
            matches!(
                g,
                GeoJsonGeometry::Polygon(_) | GeoJsonGeometry::MultiPolygon(_)
            )
        })
        .count();
    let mesh = Arc::new(VectorMesh::from_feature_table(
        &table,
        DEFAULT_VECTOR_MAX_CHORD_DEG,
    ));
    if mesh.is_empty() {
        return Err(format!(
            "'{}' contains no renderable {} geometries",
            path.display(),
            format.label()
        ));
    }
    let label_anchors = compute_table_label_anchors(&table);
    let collection = Arc::new(existing_collection.unwrap_or_else(|| table.to_geojson()));
    Ok(LoadedVectorData {
        path,
        format,
        feature_count,
        polygon_count,
        table: Arc::new(table),
        collection,
        label_anchors,
        mesh,
    })
}

/// Read, validate, reproject (if needed), spatially index, and tessellate a
/// local GeoJSON, GeoPackage (`.gpkg`), or Shapefile (`.shp`) off the UI thread.
pub(super) fn load_vector_file(path: &Path) -> Result<LoadedVectorData, String> {
    let format = detect_format(path);
    match format {
        VectorFormatKind::GeoJson | VectorFormatKind::DrawnAoi => {
            let text = read_regular_file_utf8_limited(path, MAX_GEOJSON_BYTES as u64)
                .map_err(|e| format!("failed to read '{}': {e}", path.display()))?;
            let collection = parse_geojson(&text)
                .map_err(|e| format!("failed to parse GeoJSON '{}': {e}", path.display()))?;
            let table = FeatureTable::from_geojson(&collection);
            finalize_loaded_table(
                path.to_path_buf(),
                VectorFormatKind::GeoJson,
                table,
                Some(collection),
            )
        }
        VectorFormatKind::GeoPackage => {
            let table = read_gpkg(path, &GpkgReadOptions::default())
                .map_err(|e| format!("failed to read GeoPackage '{}': {e}", path.display()))?;
            finalize_loaded_table(
                path.to_path_buf(),
                VectorFormatKind::GeoPackage,
                table,
                None,
            )
        }
        VectorFormatKind::Shapefile => {
            let table = read_shapefile(path, &ShapefileReadOptions::default())
                .map_err(|e| format!("failed to read Shapefile '{}': {e}", path.display()))?;
            finalize_loaded_table(path.to_path_buf(), VectorFormatKind::Shapefile, table, None)
        }
    }
}
