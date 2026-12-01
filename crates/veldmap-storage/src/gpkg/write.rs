//! GeoPackage (`.gpkg`) atomic writer, metadata table DDL, and QGIS-compatible
//! `gpkg_rtree_index` virtual table + trigger generation.

use std::path::Path;

use rusqlite::types::{ToSql, Value};
use rusqlite::{Connection, params, params_from_iter};
use veldmap_core::geo::{
    AttributeType, AttributeValue, ColumnSchema, FeatureTable, GeoJsonGeometry,
};

use super::binary::{encode_gpkg_binary, register_gpkg_rtree_functions};
use super::crs::ensure_gpkg_srs_row;
use super::{GpkgError, GpkgWriteOptions, MAX_GPKG_FILE_BYTES, open_gpkg_readonly, quote_ident};
use crate::StorageError;

/// GeoPackage 1.2+ SQLite `PRAGMA application_id` (`"GPKG"`).
const GPKG_APPLICATION_ID: i32 = 0x4750_4B47;
/// GeoPackage 1.3.0 SQLite `PRAGMA user_version`.
const GPKG_USER_VERSION: i32 = 10_300;

/// Core metadata tables created and owned by single-table [`write_gpkg`].
const CORE_GPKG_META_TABLES: &[&str] = &[
    "gpkg_spatial_ref_sys",
    "gpkg_contents",
    "gpkg_geometry_columns",
    "gpkg_extensions",
];

/// Optional standard OGC GeoPackage extension metadata tables that are safe to
/// replace only when empty (any populated rows would be lost on overwrite).
const OPTIONAL_GPKG_META_TABLES: &[&str] = &[
    "gpkg_metadata",
    "gpkg_metadata_reference",
    "gpkg_tile_matrix_set",
    "gpkg_tile_matrix",
    "gpkg_data_columns",
    "gpkg_data_column_constraints",
];

/// Result of inspecting an existing `.gpkg` destination before overwriting with
/// single-table [`write_gpkg`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GpkgOverwriteSafety {
    /// Destination path does not exist yet; safe to create.
    SafeNewFile,
    /// Destination is a single-table GeoPackage containing only the target
    /// feature table, its R-Tree virtual/shadow tables, and standard `gpkg_*`
    /// metadata tables; safe to atomically rewrite in place.
    SafeSingleTable,
    /// Overwriting with single-table [`write_gpkg`] would destroy additional
    /// tables, views, non-feature contents, or QGIS project/style metadata
    /// (`layer_styles`, `qgis_projects`, sibling feature/attribute/tile tables);
    /// callers must route to `"Save As…"`.
    UnsafeRequireSaveAs {
        reason: String,
        extra_tables: Vec<String>,
    },
}

fn resolve_target_layer_name<'a>(
    table: &'a FeatureTable,
    options: &'a GpkgWriteOptions,
) -> &'a str {
    options
        .layer_name
        .as_deref()
        .or_else(|| table.layer_name())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("features")
}

fn is_target_rtree_table(
    table_lower: &str,
    target_lower: &str,
    geom_cols_lower: &[String],
) -> bool {
    for geom_col in geom_cols_lower {
        let base = format!("rtree_{target_lower}_{geom_col}");
        if table_lower == base
            || table_lower == format!("{base}_node")
            || table_lower == format!("{base}_parent")
            || table_lower == format!("{base}_rowid")
        {
            return true;
        }
    }
    false
}

/// Inspect `path` via `sqlite_master` and `gpkg_contents` (across **all**
/// `data_type`s, never filtering only `data_type = 'features'`) to determine
/// whether single-table [`write_gpkg`] may safely overwrite it in place without
/// destroying QGIS metadata (`layer_styles`, `qgis_projects`), sibling feature
/// or attribute/tile tables, or populated extension metadata.
pub fn inspect_gpkg_overwrite_safety(
    path: &Path,
    target_layer_name: &str,
) -> Result<GpkgOverwriteSafety, GpkgError> {
    if !path.exists() {
        return Ok(GpkgOverwriteSafety::SafeNewFile);
    }

    let conn = match open_gpkg_readonly(path, MAX_GPKG_FILE_BYTES) {
        Ok(c) => c,
        Err(GpkgError::FileTooLarge { .. }) => {
            return Ok(GpkgOverwriteSafety::UnsafeRequireSaveAs {
                reason: "existing file exceeds GeoPackage inspection limit; use Save As…"
                    .to_owned(),
                extra_tables: Vec::new(),
            });
        }
        Err(_) => {
            return Ok(GpkgOverwriteSafety::UnsafeRequireSaveAs {
                reason: "existing file is not a readable GeoPackage database; use Save As…"
                    .to_owned(),
                extra_tables: Vec::new(),
            });
        }
    };

    let has_contents: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND lower(name) = 'gpkg_contents')",
        [],
        |r| r.get(0),
    )?;
    if !has_contents {
        return Ok(GpkgOverwriteSafety::UnsafeRequireSaveAs {
            reason: "existing SQLite file is missing gpkg_contents; use Save As…".to_owned(),
            extra_tables: Vec::new(),
        });
    }

    // Check ALL `gpkg_contents` rows across every `data_type` (features,
    // attributes, tiles, 2d-gridded-coverage, etc.).
    let mut contents_stmt =
        conn.prepare("SELECT table_name, data_type FROM gpkg_contents ORDER BY table_name ASC")?;
    let mut contents_rows = contents_stmt.query([])?;
    let mut contents: Vec<(String, String)> = Vec::new();
    while let Some(row) = contents_rows.next()? {
        contents.push((row.get(0)?, row.get(1)?));
    }

    if contents.len() > 1 {
        let extra_tables: Vec<String> = contents
            .iter()
            .filter(|(t, _)| !t.eq_ignore_ascii_case(target_layer_name))
            .map(|(t, dt)| format!("{t} ({dt})"))
            .collect();
        return Ok(GpkgOverwriteSafety::UnsafeRequireSaveAs {
            reason: format!(
                "GeoPackage contains {} layers/tables in gpkg_contents ({}); use Save As… to avoid overwriting sibling data",
                contents.len(),
                extra_tables.join(", ")
            ),
            extra_tables,
        });
    }
    if let Some((existing_table, existing_type)) = contents.first() {
        if !existing_type.eq_ignore_ascii_case("features") {
            return Ok(GpkgOverwriteSafety::UnsafeRequireSaveAs {
                reason: format!(
                    "GeoPackage contains non-feature layer '{}' (data_type='{}'); use Save As…",
                    existing_table, existing_type
                ),
                extra_tables: vec![existing_table.clone()],
            });
        }
        if !existing_table.eq_ignore_ascii_case(target_layer_name) {
            return Ok(GpkgOverwriteSafety::UnsafeRequireSaveAs {
                reason: format!(
                    "GeoPackage contains a different feature table '{}' (expected '{}'); use Save As…",
                    existing_table, target_layer_name
                ),
                extra_tables: vec![existing_table.clone()],
            });
        }
    }

    // Collect geometry column names for the target table so we only whitelist
    // that table's own R-Tree virtual & shadow tables.
    let has_geom_cols: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND lower(name) = 'gpkg_geometry_columns')",
        [],
        |r| r.get(0),
    )?;
    let mut geom_cols_lower = Vec::new();
    if has_geom_cols {
        let mut gstmt = conn.prepare(
            "SELECT column_name FROM gpkg_geometry_columns WHERE lower(table_name) = lower(?1)",
        )?;
        let mut grows = gstmt.query(params![target_layer_name])?;
        while let Some(r) = grows.next()? {
            let col: String = r.get(0)?;
            geom_cols_lower.push(col.to_ascii_lowercase());
        }
    }

    let target_lower = target_layer_name.to_ascii_lowercase();
    let mut master_stmt = conn.prepare(
        "SELECT name FROM sqlite_master WHERE type IN ('table', 'view') ORDER BY name ASC",
    )?;
    let mut master_rows = master_stmt.query([])?;
    let mut extra_tables = Vec::new();
    while let Some(row) = master_rows.next()? {
        let name: String = row.get(0)?;
        let lower = name.to_ascii_lowercase();
        if lower.starts_with("sqlite_") {
            continue;
        }
        if CORE_GPKG_META_TABLES.contains(&lower.as_str()) {
            continue;
        }
        if OPTIONAL_GPKG_META_TABLES.contains(&lower.as_str()) {
            let count_sql = format!("SELECT count(*) FROM {}", quote_ident(&name));
            let row_count: i64 = conn.query_row(&count_sql, [], |r| r.get(0)).unwrap_or(1);
            if row_count == 0 {
                continue;
            }
            extra_tables.push(name);
            continue;
        }
        if lower == target_lower {
            continue;
        }
        if is_target_rtree_table(&lower, &target_lower, &geom_cols_lower) {
            continue;
        }
        extra_tables.push(name);
    }

    if !extra_tables.is_empty() {
        return Ok(GpkgOverwriteSafety::UnsafeRequireSaveAs {
            reason: format!(
                "GeoPackage contains additional tables/views ({}); use Save As… to preserve sibling layers and QGIS metadata",
                extra_tables.join(", ")
            ),
            extra_tables,
        });
    }

    Ok(GpkgOverwriteSafety::SafeSingleTable)
}

/// Write a [`FeatureTable`] to a self-contained OGC GeoPackage (`.gpkg`) file
/// (using atomic temp-file + rename so partial files are never left behind),
/// including `gpkg_spatial_ref_sys` (valid OGC WKT1 per Req 11),
/// `gpkg_contents`, `gpkg_geometry_columns`, and optionally QGIS-compatible
/// `gpkg_rtree_index` virtual table + triggers.
///
/// Refuses with [`GpkgError::UnsafeOverwrite`] if `path` already exists and
/// contains additional tables, views, non-feature contents, or QGIS project /
/// style metadata (`layer_styles`, `qgis_projects`).
pub fn write_gpkg(
    path: &Path,
    table: &FeatureTable,
    options: &GpkgWriteOptions,
) -> Result<(), GpkgError> {
    let target_layer = resolve_target_layer_name(table, options);
    if let GpkgOverwriteSafety::UnsafeRequireSaveAs { reason, .. } =
        inspect_gpkg_overwrite_safety(path, target_layer)?
    {
        return Err(GpkgError::UnsafeOverwrite {
            path: path.display().to_string(),
            reason,
        });
    }
    crate::atomic::write_path_atomic_durable(
        path,
        |tmp_path| write_gpkg_to_path(tmp_path, table, options),
        |err| match err {
            StorageError::Io(io_err) => GpkgError::Io(io_err),
            other => GpkgError::InvalidFormat(other.to_string()),
        },
    )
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
    let layer_name = resolve_target_layer_name(table, options);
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
