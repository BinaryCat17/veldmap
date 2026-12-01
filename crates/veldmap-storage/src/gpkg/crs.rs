//! `gpkg_spatial_ref_sys` lookup and registration helpers bridging GeoPackage
//! `srs_id` rows to [`veldmap_core::geo::CrsSpec`].

use rusqlite::{Connection, OptionalExtension, params};
use veldmap_core::geo::CrsSpec;

use super::GpkgError;

const WGS84_WKT1: &str = r#"GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563,AUTHORITY["EPSG","7030"]],AUTHORITY["EPSG","6326"]],PRIMEM["Greenwich",0,AUTHORITY["EPSG","8901"]],UNIT["degree",0.0174532925199433,AUTHORITY["EPSG","9122"]],AUTHORITY["EPSG","4326"]]"#;

/// Resolve a GeoPackage `srs_id` via `gpkg_spatial_ref_sys` into a
/// [`CrsSpec`].
pub(super) fn resolve_gpkg_srs(conn: &Connection, srs_id: i32) -> Result<CrsSpec, GpkgError> {
    if srs_id == 4326 {
        // Fast-path standard WGS84 even if gpkg_spatial_ref_sys omits optional WKT2.
        return Ok(CrsSpec::wgs84());
    }

    let has_wkt2_col = table_has_column(conn, "gpkg_spatial_ref_sys", "definition_12_063")?;
    let row: Option<(String, i64, String, Option<String>)> = if has_wkt2_col {
        conn.query_row(
            "SELECT organization, organization_coordsys_id, definition, definition_12_063 \
             FROM gpkg_spatial_ref_sys WHERE srs_id = ?1",
            params![srs_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?
    } else {
        conn.query_row(
            "SELECT organization, organization_coordsys_id, definition \
             FROM gpkg_spatial_ref_sys WHERE srs_id = ?1",
            params![srs_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, None)),
        )
        .optional()?
    };

    let Some((org, org_code, def_wkt1, def_wkt2)) = row else {
        return Err(GpkgError::UnsupportedCrs {
            srs_id,
            detail: "srs_id not found in gpkg_spatial_ref_sys".to_owned(),
        });
    };

    // 1. Prefer standard EPSG code first (activates fast exact in-house UTM/GK/3857/WGS84),
    //    retaining validated source WKT1 when `from_epsg` falls back to `Proj4Projection`.
    if org.eq_ignore_ascii_case("EPSG")
        && let Ok(code) = u32::try_from(org_code)
        && code > 0
        && let Ok(crs) = CrsSpec::from_epsg(code)
    {
        return Ok(crs.with_retained_wkt1(&def_wkt1));
    }

    // 2. Try GeoPackage 1.2+ WKT2 (`definition_12_063`) if present and non-undefined,
    //    preserving validated `definition` WKT1 for GeoPackage 1.2+ Req 11 round-trips.
    if let Some(wkt2) = def_wkt2.as_deref().map(str::trim)
        && !wkt2.is_empty()
        && !wkt2.eq_ignore_ascii_case("undefined")
        && let Ok(crs) = CrsSpec::from_wkt(wkt2)
    {
        return Ok(crs.with_retained_wkt1(&def_wkt1));
    }

    // 3. Fall back to WKT1 (`definition`).
    let wkt1 = def_wkt1.trim();
    if !wkt1.is_empty() && !wkt1.eq_ignore_ascii_case("undefined") {
        return CrsSpec::from_wkt(wkt1).map_err(|err| GpkgError::UnsupportedCrs {
            srs_id,
            detail: format!("failed to parse WKT definition: {err}"),
        });
    }

    Err(GpkgError::UnsupportedCrs {
        srs_id,
        detail: format!("undefined CRS ({org}:{org_code})"),
    })
}

/// Ensure mandatory GeoPackage `gpkg_spatial_ref_sys` rows (`-1`, `0`, `4326`)
/// and a row representing `crs` exist, returning the assigned `srs_id`.
pub(super) fn ensure_gpkg_srs_row(conn: &Connection, crs: &CrsSpec) -> Result<i32, GpkgError> {
    let defaults = [
        (
            "Undefined cartesian SRS",
            -1i32,
            "NONE",
            -1i32,
            "undefined",
            "undefined cartesian coordinate reference system",
        ),
        (
            "Undefined geographic SRS",
            0i32,
            "NONE",
            0i32,
            "undefined",
            "undefined geographic coordinate reference system",
        ),
        (
            "WGS 84 geodetic",
            4326i32,
            "EPSG",
            4326i32,
            WGS84_WKT1,
            "longitude/latitude coordinates in decimal degrees on the WGS 84 spheroid",
        ),
    ];
    for (name, id, org, org_id, def, desc) in defaults {
        conn.execute(
            "INSERT OR IGNORE INTO gpkg_spatial_ref_sys \
             (srs_name, srs_id, organization, organization_coordsys_id, definition, description) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![name, id, org, org_id, def, desc],
        )?;
    }

    if let Some(epsg) = crs.standard_epsg() {
        let srs_id = i32::from(epsg);
        if srs_id == 4326 && crs.is_geographic() {
            return Ok(4326);
        }
        let def = crs
            .to_wkt1()
            .filter(|w| !w.trim().is_empty() && !w.trim().eq_ignore_ascii_case("undefined"))
            .ok_or_else(|| GpkgError::UnsupportedCrs {
                srs_id,
                detail: format!(
                    "CRS '{}' lacks an OGC WKT1 definition required by GeoPackage 1.2+ Requirement 11",
                    crs.label()
                ),
            })?;
        conn.execute(
            "INSERT OR IGNORE INTO gpkg_spatial_ref_sys \
             (srs_name, srs_id, organization, organization_coordsys_id, definition, description) \
             VALUES (?1, ?2, 'EPSG', ?3, ?4, '')",
            params![crs.label(), srs_id, srs_id, def],
        )?;
        return Ok(srs_id);
    }

    // Custom CRS without a standard EPSG code: assign a deterministic custom srs_id >= 100000.
    let srs_id: i32 = conn
        .query_row(
            "SELECT COALESCE(MAX(srs_id), 99999) + 1 FROM gpkg_spatial_ref_sys WHERE srs_id >= 100000",
            [],
            |r| r.get(0),
        )
        .unwrap_or(100_000);
    let def = crs
        .to_wkt1()
        .filter(|w| !w.trim().is_empty() && !w.trim().eq_ignore_ascii_case("undefined"))
        .ok_or_else(|| GpkgError::UnsupportedCrs {
            srs_id,
            detail: format!(
                "CRS '{}' lacks an OGC WKT1 definition required by GeoPackage 1.2+ Requirement 11",
                crs.label()
            ),
        })?;
    conn.execute(
        "INSERT OR IGNORE INTO gpkg_spatial_ref_sys \
         (srs_name, srs_id, organization, organization_coordsys_id, definition, description) \
         VALUES (?1, ?2, 'NONE', ?3, ?4, '')",
        params![crs.label(), srs_id, srs_id, def],
    )?;
    Ok(srs_id)
}

pub(super) fn table_has_column(
    conn: &Connection,
    table_name: &str,
    column_name: &str,
) -> rusqlite::Result<bool> {
    let sql = format!("PRAGMA table_info({})", super::quote_ident(table_name));
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name.eq_ignore_ascii_case(column_name) {
            return Ok(true);
        }
    }
    Ok(false)
}
