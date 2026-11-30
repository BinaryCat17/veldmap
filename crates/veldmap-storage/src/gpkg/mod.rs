//! Pure-Rust OGC GeoPackage (`.gpkg`) vector reader and writer with
//! QGIS-compatible SQLite R-Tree trigger functions (`ST_IsEmpty`, `ST_MinX`,
//! `ST_MaxX`, `ST_MinY`, `ST_MaxY`), read-only media `?immutable=1` URI
//! fallback, `gpkg_spatial_ref_sys` → WGS84 reprojection, and explicit
//! file/feature guardrails.

mod binary;
mod crs;

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::types::{ToSql, Value, ValueRef};
use rusqlite::{Connection, ErrorCode, OpenFlags, params, params_from_iter};
use thiserror::Error;
use veldmap_core::geo::{
    AttributeType, AttributeValue, ColumnSchema, CrsSpec, FeatureTable, FeatureTableBuilder,
    FeatureTableError, GeoJsonGeometry, WkbError, decode_wkb_with_crs,
};

pub use binary::register_gpkg_rtree_functions;

use binary::{encode_gpkg_binary, parse_gpkg_binary};
use crs::{ensure_gpkg_srs_row, resolve_gpkg_srs};

/// GeoPackage 1.2+ SQLite `PRAGMA application_id` (`"GPKG"`).
const GPKG_APPLICATION_ID: i32 = 0x4750_4B47;
/// GeoPackage 1.3.0 SQLite `PRAGMA user_version`.
const GPKG_USER_VERSION: i32 = 10_300;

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

/// Write a [`FeatureTable`] to a new self-contained OGC GeoPackage (`.gpkg`)
/// file (using atomic temp-file + rename so partial files are never left
/// behind), including `gpkg_spatial_ref_sys`, `gpkg_contents`,
/// `gpkg_geometry_columns`, and optionally QGIS-compatible `gpkg_rtree_index`
/// virtual table + triggers.
pub fn write_gpkg(
    path: &Path,
    table: &FeatureTable,
    options: &GpkgWriteOptions,
) -> Result<(), GpkgError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }

    let tmp_path = unique_temp_gpkg_path(path);
    let write_res = write_gpkg_to_path(&tmp_path, table, options);
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }

    // Flush file data/metadata and atomically replace destination (closing
    // SQLite handle already completed inside `write_gpkg_to_path` so Windows
    // rename succeeds cleanly; Windows `FlushFileBuffers` requires write access).
    if let Err(err) = std::fs::OpenOptions::new()
        .write(true)
        .open(&tmp_path)
        .and_then(|f| f.sync_all())
    {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(GpkgError::Io(err));
    }
    if let Err(err) = crate::atomic::rename_replace(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(GpkgError::Io(err));
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        crate::atomic::sync_parent_dir(parent);
    }
    Ok(())
}

fn unique_temp_gpkg_path(dest: &Path) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let pid = std::process::id();
    let mut name = dest
        .file_name()
        .map(|s| s.to_os_string())
        .unwrap_or_else(|| std::ffi::OsString::from("output.gpkg"));
    name.push(format!(".tmp.{pid}.{nanos}"));
    dest.with_file_name(name)
}

fn write_gpkg_to_path(
    tmp_path: &Path,
    table: &FeatureTable,
    options: &GpkgWriteOptions,
) -> Result<(), GpkgError> {
    let mut conn = Connection::open(tmp_path)?;
    // Use DELETE journal mode so exported GeoPackages are single portable files
    // without stray `-wal`/`-shm` sidecars.
    conn.pragma_update(None, "journal_mode", "DELETE")?;
    conn.pragma_update(None, "application_id", GPKG_APPLICATION_ID)?;
    conn.pragma_update(None, "user_version", GPKG_USER_VERSION)?;
    register_gpkg_rtree_functions(&conn)?;

    create_gpkg_metadata_tables(&conn)?;

    let crs = table.source_crs();
    let srs_id = ensure_gpkg_srs_row(&conn, crs)?;
    let layer_name = options
        .layer_name
        .as_deref()
        .or_else(|| table.layer_name())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("features");
    let geom_type_sql = infer_gpkg_geometry_type(table);

    // Choose non-colliding primary-key and geometry column names.
    let fid_col = unique_column_name("fid", table.schema());
    let geom_col = unique_column_name("geom", table.schema());

    let mut col_defs = vec![
        format!(
            "{} INTEGER PRIMARY KEY AUTOINCREMENT",
            quote_ident(&fid_col)
        ),
        format!("{} {geom_type_sql}", quote_ident(&geom_col)),
    ];
    for col in table.schema() {
        col_defs.push(format!(
            "{} {}",
            quote_ident(&col.name),
            attribute_type_to_sqlite(col.data_type)
        ));
    }
    let create_table_sql = format!(
        "CREATE TABLE {} ({})",
        quote_ident(layer_name),
        col_defs.join(", ")
    );
    conn.execute_batch(&create_table_sql)?;

    // Insert `gpkg_contents` BEFORE `gpkg_geometry_columns` to satisfy
    // `fk_gc_tn (table_name -> gpkg_contents.table_name)`.
    conn.execute(
        "INSERT INTO gpkg_contents \
         (table_name, data_type, identifier, description, last_change, min_x, min_y, max_x, max_y, srs_id) \
         VALUES (?1, 'features', ?2, ?3, strftime('%Y-%m-%dT%H:%M:%fZ','now'), NULL, NULL, NULL, NULL, ?4)",
        params![layer_name, layer_name, &options.description, srs_id],
    )?;

    conn.execute(
        "INSERT INTO gpkg_geometry_columns \
         (table_name, column_name, geometry_type_name, srs_id, z, m) \
         VALUES (?1, ?2, ?3, ?4, 0, 0)",
        params![layer_name, &geom_col, geom_type_sql, srs_id],
    )?;

    if options.create_rtree {
        create_gpkg_rtree_and_triggers(&conn, layer_name, &fid_col, &geom_col)?;
    }

    // Insert all feature rows inside one transaction, accumulating layer extent.
    let tx = conn.transaction()?;
    let mut insert_cols = Vec::with_capacity(table.schema().len() + 1);
    insert_cols.push(quote_ident(&geom_col));
    for col in table.schema() {
        insert_cols.push(quote_ident(&col.name));
    }
    let placeholders: Vec<String> = (1..=insert_cols.len()).map(|i| format!("?{i}")).collect();
    let insert_sql = format!(
        "INSERT INTO {} ({}) VALUES ({})",
        quote_ident(layer_name),
        insert_cols.join(", "),
        placeholders.join(", ")
    );

    let mut extent: Option<[f64; 4]> = None; // [min_x, min_y, max_x, max_y]
    {
        let mut stmt = tx.prepare(&insert_sql)?;
        let mut bound_values: Vec<Value> = Vec::with_capacity(insert_cols.len());
        for row in 0..table.len() {
            bound_values.clear();
            match table.geometry(row) {
                Some(geom) => {
                    let (blob, env_xy) = encode_gpkg_binary(geom, srs_id, crs)?;
                    if let Some([minx, maxx, miny, maxy]) = env_xy {
                        extent = Some(match extent {
                            Some([ex0, ey0, ex1, ey1]) => {
                                [ex0.min(minx), ey0.min(miny), ex1.max(maxx), ey1.max(maxy)]
                            }
                            None => [minx, miny, maxx, maxy],
                        });
                    }
                    bound_values.push(Value::Blob(blob));
                }
                None => bound_values.push(Value::Null),
            }
            for col_idx in 0..table.schema().len() {
                let val = table
                    .column_by_index(col_idx)
                    .map_or(AttributeValue::Null, |c| c.get(row));
                bound_values.push(attribute_to_sqlite_value(val));
            }
            let refs: Vec<&dyn ToSql> = bound_values.iter().map(|v| v as &dyn ToSql).collect();
            stmt.execute(params_from_iter(refs))?;
        }
    }

    let (min_x, min_y, max_x, max_y) = match extent {
        Some([x0, y0, x1, y1]) => (Some(x0), Some(y0), Some(x1), Some(y1)),
        None => (None, None, None, None),
    };
    tx.execute(
        "UPDATE gpkg_contents \
         SET min_x = ?1, min_y = ?2, max_x = ?3, max_y = ?4, \
             last_change = strftime('%Y-%m-%dT%H:%M:%fZ','now') \
         WHERE table_name = ?5",
        params![min_x, min_y, max_x, max_y, layer_name],
    )?;
    tx.commit()?;
    drop(conn);
    Ok(())
}

fn create_gpkg_metadata_tables(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS gpkg_spatial_ref_sys (
            srs_name TEXT NOT NULL,
            srs_id INTEGER NOT NULL PRIMARY KEY,
            organization TEXT NOT NULL,
            organization_coordsys_id INTEGER NOT NULL,
            definition TEXT NOT NULL,
            description TEXT
        );
        CREATE TABLE IF NOT EXISTS gpkg_contents (
            table_name TEXT NOT NULL PRIMARY KEY,
            data_type TEXT NOT NULL,
            identifier TEXT UNIQUE,
            description TEXT DEFAULT '',
            last_change DATETIME NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
            min_x DOUBLE,
            min_y DOUBLE,
            max_x DOUBLE,
            max_y DOUBLE,
            srs_id INTEGER,
            CONSTRAINT fk_gc_r_srs_id FOREIGN KEY (srs_id) REFERENCES gpkg_spatial_ref_sys(srs_id)
        );
        CREATE TABLE IF NOT EXISTS gpkg_geometry_columns (
            table_name TEXT NOT NULL,
            column_name TEXT NOT NULL,
            geometry_type_name TEXT NOT NULL,
            srs_id INTEGER NOT NULL,
            z TINYINT NOT NULL,
            m TINYINT NOT NULL,
            CONSTRAINT pk_geom_cols PRIMARY KEY (table_name, column_name),
            CONSTRAINT uk_gc_table_name UNIQUE (table_name),
            CONSTRAINT fk_gc_tn FOREIGN KEY (table_name) REFERENCES gpkg_contents(table_name),
            CONSTRAINT fk_gc_srs FOREIGN KEY (srs_id) REFERENCES gpkg_spatial_ref_sys(srs_id)
        );
        CREATE TABLE IF NOT EXISTS gpkg_extensions (
            table_name TEXT,
            column_name TEXT,
            extension_name TEXT NOT NULL,
            definition TEXT NOT NULL,
            scope TEXT NOT NULL,
            CONSTRAINT ge_tce UNIQUE (table_name, column_name, extension_name)
        );",
    )
}

fn create_gpkg_rtree_and_triggers(
    conn: &Connection,
    table_name: &str,
    fid_col: &str,
    geom_col: &str,
) -> rusqlite::Result<()> {
    let rtree_name = format!("rtree_{table_name}_{geom_col}");
    let q_rtree = quote_ident(&rtree_name);
    let q_table = quote_ident(table_name);
    let q_fid = quote_ident(fid_col);
    let q_geom = quote_ident(geom_col);

    let trig_insert = quote_ident(&format!("{rtree_name}_insert"));
    let trig_update1 = quote_ident(&format!("{rtree_name}_update1"));
    let trig_update2 = quote_ident(&format!("{rtree_name}_update2"));
    let trig_update3 = quote_ident(&format!("{rtree_name}_update3"));
    let trig_update4 = quote_ident(&format!("{rtree_name}_update4"));
    let trig_delete = quote_ident(&format!("{rtree_name}_delete"));

    let ddl = format!(
        "CREATE VIRTUAL TABLE {q_rtree} USING rtree(id, minx, maxx, miny, maxy);

        CREATE TRIGGER {trig_insert} AFTER INSERT ON {q_table}
        WHEN (NEW.{q_geom} NOT NULL AND NOT ST_IsEmpty(NEW.{q_geom}))
        BEGIN
            INSERT OR REPLACE INTO {q_rtree} VALUES (
                NEW.{q_fid},
                ST_MinX(NEW.{q_geom}), ST_MaxX(NEW.{q_geom}),
                ST_MinY(NEW.{q_geom}), ST_MaxY(NEW.{q_geom})
            );
        END;

        CREATE TRIGGER {trig_update1} AFTER UPDATE OF {q_geom} ON {q_table}
        WHEN OLD.{q_fid} = NEW.{q_fid} AND (NEW.{q_geom} NOT NULL AND NOT ST_IsEmpty(NEW.{q_geom}))
        BEGIN
            INSERT OR REPLACE INTO {q_rtree} VALUES (
                NEW.{q_fid},
                ST_MinX(NEW.{q_geom}), ST_MaxX(NEW.{q_geom}),
                ST_MinY(NEW.{q_geom}), ST_MaxY(NEW.{q_geom})
            );
        END;

        CREATE TRIGGER {trig_update2} AFTER UPDATE OF {q_geom} ON {q_table}
        WHEN OLD.{q_fid} = NEW.{q_fid} AND (NEW.{q_geom} IS NULL OR ST_IsEmpty(NEW.{q_geom}))
        BEGIN
            DELETE FROM {q_rtree} WHERE id = OLD.{q_fid};
        END;

        CREATE TRIGGER {trig_update3} AFTER UPDATE ON {q_table}
        WHEN OLD.{q_fid} != NEW.{q_fid} AND (NEW.{q_geom} NOT NULL AND NOT ST_IsEmpty(NEW.{q_geom}))
        BEGIN
            DELETE FROM {q_rtree} WHERE id = OLD.{q_fid};
            INSERT OR REPLACE INTO {q_rtree} VALUES (
                NEW.{q_fid},
                ST_MinX(NEW.{q_geom}), ST_MaxX(NEW.{q_geom}),
                ST_MinY(NEW.{q_geom}), ST_MaxY(NEW.{q_geom})
            );
        END;

        CREATE TRIGGER {trig_update4} AFTER UPDATE ON {q_table}
        WHEN OLD.{q_fid} != NEW.{q_fid} AND (NEW.{q_geom} IS NULL OR ST_IsEmpty(NEW.{q_geom}))
        BEGIN
            DELETE FROM {q_rtree} WHERE id = OLD.{q_fid};
        END;

        CREATE TRIGGER {trig_delete} AFTER DELETE ON {q_table}
        WHEN OLD.{q_geom} NOT NULL
        BEGIN
            DELETE FROM {q_rtree} WHERE id = OLD.{q_fid};
        END;"
    );
    conn.execute_batch(&ddl)?;

    conn.execute(
        "INSERT OR IGNORE INTO gpkg_extensions \
         (table_name, column_name, extension_name, definition, scope) \
         VALUES (?1, ?2, 'gpkg_rtree_index', 'http://www.geopackage.org/spec/#extension_rtree', 'write-only')",
        params![table_name, geom_col],
    )?;
    Ok(())
}

fn unique_column_name(base: &str, schema: &[ColumnSchema]) -> String {
    if !schema.iter().any(|c| c.name.eq_ignore_ascii_case(base)) {
        return base.to_owned();
    }
    let mut n = 1usize;
    loop {
        let candidate = format!("{base}_{n}");
        if !schema
            .iter()
            .any(|c| c.name.eq_ignore_ascii_case(&candidate))
        {
            return candidate;
        }
        n += 1;
    }
}

fn infer_gpkg_geometry_type(table: &FeatureTable) -> &'static str {
    let mut seen: Option<&'static str> = None;
    for geom in table.geometries().iter().flatten() {
        let kind = match geom {
            GeoJsonGeometry::Point(_) => "POINT",
            GeoJsonGeometry::MultiPoint(_) => "MULTIPOINT",
            GeoJsonGeometry::LineString(_) => "LINESTRING",
            GeoJsonGeometry::MultiLineString(_) => "MULTILINESTRING",
            GeoJsonGeometry::Polygon(_) => "POLYGON",
            GeoJsonGeometry::MultiPolygon(_) => "MULTIPOLYGON",
        };
        match seen {
            None => seen = Some(kind),
            Some(prev) if prev == kind => {}
            Some(_) => return "GEOMETRY",
        }
    }
    seen.unwrap_or("GEOMETRY")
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

fn attribute_type_to_sqlite(ty: AttributeType) -> &'static str {
    match ty {
        AttributeType::Bool => "BOOLEAN",
        AttributeType::Int => "INTEGER",
        AttributeType::Float => "REAL",
        AttributeType::Text => "TEXT",
        AttributeType::Date => "DATE",
        AttributeType::DateTime => "DATETIME",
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

fn attribute_to_sqlite_value(v: AttributeValue) -> Value {
    match v {
        AttributeValue::Null => Value::Null,
        AttributeValue::Bool(b) => Value::Integer(i64::from(b)),
        AttributeValue::Int(i) => Value::Integer(i),
        AttributeValue::Float(f) => {
            if f.is_finite() {
                Value::Real(f)
            } else {
                Value::Null
            }
        }
        AttributeValue::Text(s) | AttributeValue::Date(s) | AttributeValue::DateTime(s) => {
            Value::Text(s)
        }
    }
}

#[cfg(test)]
#[path = "gpkg_tests.rs"]
mod tests;
