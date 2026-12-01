//! Durable `.gpkg` / `.geojson` write helpers and `sqlite_master` overwrite
//! safety policy evaluation for [`super::VectorEditSession`].

use std::path::Path;

use veldmap_core::geo::{FeatureTable, export_geojson_feature_collection};
use veldmap_storage::{
    GpkgOverwriteSafety, GpkgWriteOptions, inspect_gpkg_overwrite_safety, write_atomic_durable,
    write_gpkg,
};

use crate::vectors::VectorFormatKind;

use super::types::EditSavePolicy;

/// Evaluate whether a vector layer backed by `(path, format, builtin_aoi_id)`
/// may safely overwrite in place or must route to `"Save As .gpkg / .geojson"`.
pub(crate) fn evaluate_save_policy(
    path: &Path,
    format: VectorFormatKind,
    builtin_aoi_id: Option<&str>,
    target_layer_name: &str,
) -> EditSavePolicy {
    if builtin_aoi_id.is_some() || path.as_os_str().is_empty() {
        return EditSavePolicy::RequireSaveAs {
            reason: "Unsaved or built-in layer — use Save As (.gpkg or .geojson).".to_owned(),
        };
    }
    match format {
        VectorFormatKind::Shapefile => EditSavePolicy::RequireSaveAs {
            reason: "ESRI Shapefiles (.shp) are read-only — use Save As .gpkg or .geojson."
                .to_owned(),
        },
        VectorFormatKind::DrawnAoi => EditSavePolicy::RequireSaveAs {
            reason: "Drawn layer has no file on disk — use Save As .gpkg or .geojson.".to_owned(),
        },
        VectorFormatKind::GeoJson => EditSavePolicy::InPlaceAllowed {
            path: path.to_path_buf(),
            format: VectorFormatKind::GeoJson,
        },
        VectorFormatKind::GeoPackage => {
            match inspect_gpkg_overwrite_safety(path, target_layer_name) {
                Ok(GpkgOverwriteSafety::SafeNewFile | GpkgOverwriteSafety::SafeSingleTable) => {
                    EditSavePolicy::InPlaceAllowed {
                        path: path.to_path_buf(),
                        format: VectorFormatKind::GeoPackage,
                    }
                }
                Ok(GpkgOverwriteSafety::UnsafeRequireSaveAs { reason, .. }) => {
                    EditSavePolicy::RequireSaveAs { reason }
                }
                Err(err) => EditSavePolicy::RequireSaveAs {
                    reason: format!("Cannot verify GeoPackage safety ({err}); use Save As…"),
                },
            }
        }
    }
}

/// Write `table` durably to `path` as either OGC GeoPackage (`.gpkg`, enforcing
/// `sqlite_master` overwrite safety and OGC WKT1 Req 11) or RFC 7946 GeoJSON
/// (`.geojson`).
pub(crate) fn write_table_to_path(
    path: &Path,
    format: VectorFormatKind,
    table: &FeatureTable,
) -> Result<(), String> {
    match format {
        VectorFormatKind::GeoPackage => {
            let opts = GpkgWriteOptions {
                layer_name: table.layer_name().map(str::to_owned),
                description: "Authored with VeldMap".to_owned(),
                create_rtree: true,
            };
            write_gpkg(path, table, &opts)
                .map_err(|e| format!("failed to write GeoPackage '{}': {e}", path.display()))
        }
        VectorFormatKind::GeoJson | VectorFormatKind::DrawnAoi => {
            let fc = table.to_geojson();
            let payload = export_geojson_feature_collection(&fc);
            write_atomic_durable(path, payload.as_bytes())
                .map_err(|e| format!("failed to write GeoJSON '{}': {e}", path.display()))
        }
        VectorFormatKind::Shapefile => Err(
            "ESRI Shapefiles (.shp) are read-only; save as GeoPackage (.gpkg) or GeoJSON (.geojson)."
                .to_owned(),
        ),
    }
}
