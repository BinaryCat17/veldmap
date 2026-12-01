//! Pure-Rust OGC GeoPackage (`.gpkg`) vector reader and writer with
//! QGIS-compatible SQLite R-Tree trigger functions (`ST_IsEmpty`, `ST_MinX`,
//! `ST_MaxX`, `ST_MinY`, `ST_MaxY`), read-only media `?immutable=1` URI
//! fallback, `gpkg_spatial_ref_sys` → WGS84 reprojection, and explicit
//! file/feature guardrails.

mod binary;
mod crs;
mod write;

use std::path::Path;

use rusqlite::types::ValueRef;
use rusqlite::{Connection, ErrorCode, OpenFlags};
use thiserror::Error;
use veldmap_core::geo::{
    AttributeType, AttributeValue, ColumnSchema, CrsSpec, FeatureTable, FeatureTableBuilder,
    FeatureTableError, WkbError, decode_wkb_with_crs,
};

pub use binary::register_gpkg_rtree_functions;
pub use write::{GpkgOverwriteSafety, inspect_gpkg_overwrite_safety, write_gpkg};

use binary::parse_gpkg_binary;
use crs::resolve_gpkg_srs;

/// Default maximum `.gpkg` file size (`512 MiB`) enforced before opening.
pub const MAX_GPKG_FILE_BYTES: u64 = 512 * 1024 * 1024;

/// Default maximum feature count loaded from a single `.gpkg` layer.
pub const MAX_GPKG_FEATURES: usize = 250_000;

/// Default maximum per-feature geometry blob length (`32 MiB`).
pub const MAX_GPKG_GEOMETRY_BYTES: usize = 32 * 1024 * 1024;

/// Errors produced while reading or writing OGC GeoPackage (`.gpkg`) files.
#[derive(Debug, Error)]
pub enum GpkgError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("WKB error: {0}")]
    Wkb(#[from] WkbError),
    #[error("feature table error: {0}")]
    Table(#[from] FeatureTableError),
    #[error("GeoPackage file '{path}' exceeds {limit_bytes} B limit")]
    FileTooLarge { path: String, limit_bytes: u64 },
    #[error("GeoPackage exceeds safety limit: {0}")]
    LimitExceeded(String),
    #[error("invalid GeoPackage structure: {0}")]
    InvalidFormat(String),
    #[error("GeoPackage layer not found: '{0}'")]
    LayerNotFound(String),
    #[error("unsupported GeoPackage CRS (srs_id={srs_id}): {detail}")]
    UnsupportedCrs { srs_id: i32, detail: String },
    #[error("refusing to overwrite GeoPackage '{path}': {reason}")]
    UnsafeOverwrite { path: String, reason: String },
}

/// Metadata summary of a vector feature layer inside a GeoPackage.
#[derive(Clone, Debug, PartialEq)]
pub struct GpkgLayerInfo {
    pub table_name: String,
    pub identifier: Option<String>,
    pub description: Option<String>,
    pub geometry_column: String,
    pub geometry_type: String,
    pub srs_id: i32,
    /// Optional `[min_x, min_y, max_x, max_y]` in the layer's native CRS.
    pub bbox: Option<[f64; 4]>,
}

/// Configuration and safety guardrails for [`read_gpkg`].
#[derive(Clone, Debug)]
pub struct GpkgReadOptions {
    /// Specific feature layer (`table_name`) to load; defaults to the first
    /// feature layer listed in `gpkg_contents`.
    pub layer_name: Option<String>,
    /// Optional caller-supplied CRS override (ignoring `gpkg_spatial_ref_sys`).
    pub crs_override: Option<CrsSpec>,
    /// Maximum `.gpkg` file size in bytes (default: [`MAX_GPKG_FILE_BYTES`]).
    pub max_file_bytes: u64,
    /// Maximum feature rows to load (default: [`MAX_GPKG_FEATURES`]).
    pub max_features: usize,
    /// Maximum byte size of any single geometry blob (default: [`MAX_GPKG_GEOMETRY_BYTES`]).
    pub max_geometry_bytes: usize,
}

impl Default for GpkgReadOptions {
    fn default() -> Self {
        Self {
            layer_name: None,
            crs_override: None,
            max_file_bytes: MAX_GPKG_FILE_BYTES,
            max_features: MAX_GPKG_FEATURES,
            max_geometry_bytes: MAX_GPKG_GEOMETRY_BYTES,
        }
    }
}

/// Configuration for [`write_gpkg`].
#[derive(Clone, Debug)]
pub struct GpkgWriteOptions {
    /// Feature table name inside the GeoPackage (defaults to
    /// `table.layer_name()` or `"features"`).
    pub layer_name: Option<String>,
    /// Human-readable description written to `gpkg_contents.description`.
    pub description: String,
    /// Whether to create a QGIS-compatible SQLite R-Tree virtual table and
    /// `gpkg_rtree_index` triggers (default: `true`).
    pub create_rtree: bool,
}

impl Default for GpkgWriteOptions {
    fn default() -> Self {
        Self {
            layer_name: None,
            description: String::new(),
            create_rtree: true,
        }
    }
}

/// Quote a SQLite identifier safely (`"..."`, doubling internal `"`).
pub(super) fn quote_ident(ident: &str) -> String {
    let mut out = String::with_capacity(ident.len() + 2);
    out.push('"');
    for ch in ident.chars() {
        if ch == '"' {
            out.push('"');
        }
        out.push(ch);
    }
    out.push('"');
    out
}

/// Format a filesystem path as a SQLite `file:...?immutable=1` URI suitable for
/// opening WAL-mode `.gpkg` databases located on read-only media where SQLite
/// cannot create `-shm` sidecar files.
pub(super) fn sqlite_immutable_uri(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let normalized = raw.replace('\\', "/");
    let stripped = normalized.strip_prefix("//?/").unwrap_or(&normalized);
    let mut uri = String::with_capacity(stripped.len() + 24);
    uri.push_str("file:");
    if stripped.starts_with('/') {
        // Unix absolute path: `file:///abs/path`
        uri.push_str("//");
    } else if stripped.as_bytes().get(1) == Some(&b':') {
        // Windows drive path `C:/...`: `file:///C:/...`
        uri.push_str("///");
    }
    for ch in stripped.chars() {
        match ch {
            '?' => uri.push_str("%3F"),
            '#' => uri.push_str("%23"),
            '%' => uri.push_str("%25"),
            ' ' => uri.push_str("%20"),
            other => uri.push(other),
        }
    }
    uri.push_str("?immutable=1");
    uri
}

fn should_retry_immutable(err: &rusqlite::Error) -> bool {
    matches!(
        err.sqlite_error_code(),
        Some(
            ErrorCode::ReadOnly
                | ErrorCode::CannotOpen
                | ErrorCode::SystemIoFailure
                | ErrorCode::PermissionDenied
        )
    )
}

/// Open a `.gpkg` file read-only with file-size validation and automatic
/// `?immutable=1` URI fallback for WAL-mode GeoPackages on read-only media.
fn open_gpkg_readonly(path: &Path, max_file_bytes: u64) -> Result<Connection, GpkgError> {
    let meta = std::fs::metadata(path)?;
    if !meta.is_file() {
        return Err(GpkgError::InvalidFormat(format!(
            "'{}' is not a regular file",
            path.display()
        )));
    }
    if meta.len() > max_file_bytes {
        return Err(GpkgError::FileTooLarge {
            path: path.display().to_string(),
            limit_bytes: max_file_bytes,
        });
    }

    let std_flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let first_attempt = Connection::open_with_flags(path, std_flags).and_then(|conn| {
        let _: i64 = conn.query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get(0))?;
        Ok(conn)
    });
    match first_attempt {
        Ok(conn) => Ok(conn),
        Err(err) if should_retry_immutable(&err) => {
            let uri = sqlite_immutable_uri(path);
            let uri_flags = OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NO_MUTEX;
            let conn = Connection::open_with_flags(&uri, uri_flags)?;
            let _: i64 = conn.query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get(0))?;
            Ok(conn)
        }
        Err(err) => Err(GpkgError::Sqlite(err)),
    }
}

/// Open an existing GeoPackage read-write and immediately register the 5
/// QGIS-compatible SQLite R-Tree trigger functions (`ST_IsEmpty`, `ST_MinX`,
/// `ST_MaxX`, `ST_MinY`, `ST_MaxY`) so subsequent `INSERT`/`UPDATE`/`DELETE`
/// statements maintain existing `rtree_*` spatial indices transparently.
pub fn open_gpkg_readwrite(path: &Path) -> Result<Connection, GpkgError> {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags)?;
    register_gpkg_rtree_functions(&conn)?;
    Ok(conn)
}

/// List all vector feature layers (`data_type = 'features'`) in a GeoPackage.
pub fn list_gpkg_layers(path: &Path) -> Result<Vec<GpkgLayerInfo>, GpkgError> {
    let conn = open_gpkg_readonly(path, MAX_GPKG_FILE_BYTES)?;
    list_gpkg_layers_conn(&conn)
}

fn list_gpkg_layers_conn(conn: &Connection) -> Result<Vec<GpkgLayerInfo>, GpkgError> {
    let has_contents: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'gpkg_contents')",
        [],
        |r| r.get(0),
    )?;
    let has_geom_cols: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'gpkg_geometry_columns')",
        [],
        |r| r.get(0),
    )?;
    if !has_contents || !has_geom_cols {
        return Err(GpkgError::InvalidFormat(
            "database is missing gpkg_contents or gpkg_geometry_columns".to_owned(),
        ));
    }

    let mut stmt = conn.prepare(
        "SELECT c.table_name, c.identifier, c.description, \
                g.column_name, g.geometry_type_name, COALESCE(g.srs_id, c.srs_id, 4326), \
                c.min_x, c.min_y, c.max_x, c.max_y \
         FROM gpkg_contents c \
         INNER JOIN gpkg_geometry_columns g ON c.table_name = g.table_name \
         WHERE lower(c.data_type) = 'features' \
         ORDER BY c.table_name ASC",
    )?;
    let mut rows = stmt.query([])?;
    let mut layers = Vec::new();
    while let Some(row) = rows.next()? {
        let min_x: Option<f64> = row.get(6)?;
        let min_y: Option<f64> = row.get(7)?;
        let max_x: Option<f64> = row.get(8)?;
        let max_y: Option<f64> = row.get(9)?;
        let bbox = match (min_x, min_y, max_x, max_y) {
            (Some(x0), Some(y0), Some(x1), Some(y1))
                if x0.is_finite() && y0.is_finite() && x1.is_finite() && y1.is_finite() =>
            {
                Some([x0, y0, x1, y1])
            }
            _ => None,
        };
        layers.push(GpkgLayerInfo {
            table_name: row.get(0)?,
            identifier: row.get(1)?,
            description: row.get(2)?,
            geometry_column: row.get(3)?,
            geometry_type: row.get(4)?,
            srs_id: row.get(5)?,
            bbox,
        });
    }
    Ok(layers)
}

/// Read a vector feature layer from a GeoPackage (`.gpkg`) into a spatially
/// indexed WGS84 [`FeatureTable`], reprojecting from `gpkg_spatial_ref_sys` and
/// preserving the original [`CrsSpec`] on [`FeatureTable::source_crs`].
pub fn read_gpkg(path: &Path, options: &GpkgReadOptions) -> Result<FeatureTable, GpkgError> {
    let conn = open_gpkg_readonly(path, options.max_file_bytes)?;
    let layers = list_gpkg_layers_conn(&conn)?;
    let layer = match options.layer_name.as_deref() {
        Some(target) => layers
            .into_iter()
            .find(|l| l.table_name == target)
            .ok_or_else(|| GpkgError::LayerNotFound(target.to_owned()))?,
        None => layers
            .into_iter()
            .next()
            .ok_or_else(|| GpkgError::LayerNotFound("<any feature layer>".to_owned()))?,
    };

    let source_crs = match options.crs_override.as_ref() {
        Some(crs) => crs.clone(),
        None => resolve_gpkg_srs(&conn, layer.srs_id)?,
    };

    // Inspect table columns via PRAGMA table_info.
    let pragma_sql = format!("PRAGMA table_info({})", quote_ident(&layer.table_name));
    let mut pragma_stmt = conn.prepare(&pragma_sql)?;
    let mut col_rows = pragma_stmt.query([])?;
    let mut pk_col: Option<String> = None;
    let mut attr_cols: Vec<(String, AttributeType)> = Vec::new();
    let mut found_geom_col = false;
    while let Some(r) = col_rows.next()? {
        let col_name: String = r.get(1)?;
        let declared_type: String = r.get(2)?;
        let is_pk: i64 = r.get(5)?;
        if col_name.eq_ignore_ascii_case(&layer.geometry_column) {
            found_geom_col = true;
            continue;
        }
        if is_pk > 0 && pk_col.is_none() {
            pk_col = Some(col_name);
            continue;
        }
        attr_cols.push((col_name, map_sqlite_type(&declared_type)));
    }
    if !found_geom_col {
        return Err(GpkgError::InvalidFormat(format!(
            "geometry column '{}' not found in table '{}'",
            layer.geometry_column, layer.table_name
        )));
    }

    // Build deterministic SELECT query with safely quoted identifiers.
    let mut select_cols = Vec::with_capacity(attr_cols.len() + 2);
    if let Some(pk) = &pk_col {
        select_cols.push(quote_ident(pk));
    } else {
        select_cols.push("rowid".to_owned());
    }
    select_cols.push(quote_ident(&layer.geometry_column));
    for (name, _) in &attr_cols {
        select_cols.push(quote_ident(name));
    }
    let query_sql = format!(
        "SELECT {} FROM {}",
        select_cols.join(", "),
        quote_ident(&layer.table_name)
    );

    let schema: Vec<ColumnSchema> = attr_cols
        .iter()
        .map(|(name, ty)| ColumnSchema::new(name.clone(), *ty))
        .collect();
    let mut builder =
        FeatureTableBuilder::new(source_crs.clone(), schema)?.with_layer_name(&layer.table_name);

    let mut stmt = conn.prepare(&query_sql)?;
    let mut rows = stmt.query([])?;
    let mut count = 0usize;
    while let Some(row) = rows.next()? {
        count += 1;
        if count > options.max_features {
            return Err(GpkgError::LimitExceeded(format!(
                "layer '{}' exceeds max_features limit ({})",
                layer.table_name, options.max_features
            )));
        }

        let id_str = match row.get_ref(0)? {
            ValueRef::Null => None,
            ValueRef::Integer(i) => Some(i.to_string()),
            ValueRef::Real(f) => Some(f.to_string()),
            ValueRef::Text(t) => Some(String::from_utf8_lossy(t).into_owned()),
            ValueRef::Blob(_) => None,
        };

        let geom = match row.get_ref(1)? {
            ValueRef::Null => None,
            ValueRef::Blob(blob) => {
                if blob.len() > options.max_geometry_bytes {
                    return Err(GpkgError::LimitExceeded(format!(
                        "geometry blob ({} B) exceeds {} B limit",
                        blob.len(),
                        options.max_geometry_bytes
                    )));
                }
                let parsed = parse_gpkg_binary(blob)?;
                if parsed.is_empty {
                    None
                } else {
                    decode_wkb_with_crs(parsed.wkb, &source_crs)?
                }
            }
            _ => {
                return Err(GpkgError::InvalidFormat(format!(
                    "non-blob value in geometry column '{}'",
                    layer.geometry_column
                )));
            }
        };

        let mut values = Vec::with_capacity(attr_cols.len());
        let mut display_name: Option<String> = None;
        for (i, (col_name, col_type)) in attr_cols.iter().enumerate() {
            let val = read_sqlite_attribute(row.get_ref(i + 2)?, *col_type);
            if display_name.is_none()
                && matches!(
                    col_name.to_ascii_lowercase().as_str(),
                    "name" | "title" | "label"
                )
                && let Some(s) = val.as_str().map(str::trim).filter(|s| !s.is_empty())
            {
                display_name = Some(s.to_owned());
            }
            values.push(val);
        }

        builder.push_row(id_str, display_name, geom, values)?;
    }

    Ok(builder.finish())
}

fn map_sqlite_type(declared: &str) -> AttributeType {
    let upper = declared.trim().to_ascii_uppercase();
    if upper.contains("BOOL") {
        AttributeType::Bool
    } else if upper.contains("DATETIME") || upper.contains("TIMESTAMP") {
        AttributeType::DateTime
    } else if upper == "DATE" {
        AttributeType::Date
    } else if upper.contains("INT") {
        AttributeType::Int
    } else if upper.contains("REAL")
        || upper.contains("DOUBLE")
        || upper.contains("FLOAT")
        || upper.contains("NUM")
        || upper.contains("DEC")
    {
        AttributeType::Float
    } else {
        AttributeType::Text
    }
}

fn read_sqlite_attribute(v: ValueRef<'_>, col_type: AttributeType) -> AttributeValue {
    match v {
        ValueRef::Null => AttributeValue::Null,
        ValueRef::Integer(i) => match col_type {
            AttributeType::Bool => AttributeValue::Bool(i != 0),
            AttributeType::Float => AttributeValue::Float(i as f64),
            _ => AttributeValue::Int(i),
        },
        ValueRef::Real(f) => {
            if f.is_finite() {
                AttributeValue::Float(f)
            } else {
                AttributeValue::Null
            }
        }
        ValueRef::Text(bytes) => {
            let s = String::from_utf8_lossy(bytes).into_owned();
            match col_type {
                AttributeType::Date => AttributeValue::Date(s),
                AttributeType::DateTime => AttributeValue::DateTime(s),
                AttributeType::Bool => match s.trim().to_ascii_lowercase().as_str() {
                    "1" | "true" | "t" | "yes" => AttributeValue::Bool(true),
                    "0" | "false" | "f" | "no" => AttributeValue::Bool(false),
                    _ => AttributeValue::Text(s),
                },
                _ => AttributeValue::Text(s),
            }
        }
        ValueRef::Blob(b) => AttributeValue::Text(format!("<blob {} B>", b.len())),
    }
}

#[cfg(test)]
#[path = "gpkg_tests.rs"]
mod tests;
