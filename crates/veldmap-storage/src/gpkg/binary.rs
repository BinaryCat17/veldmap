//! GeoPackage Standard Binary (`GP`) geometry header codec and QGIS-compatible
//! SQLite R-Tree trigger scalar functions (`ST_IsEmpty`, `ST_MinX`, `ST_MaxX`,
//! `ST_MinY`, `ST_MaxY`).

use rusqlite::Connection;
use rusqlite::functions::FunctionFlags;
use rusqlite::types::ValueRef;
use veldmap_core::geo::{CrsSpec, GeoJsonGeometry, encode_wkb_with_crs, wkb_raw_bbox};

use super::GpkgError;

const GP_MAGIC: [u8; 2] = *b"GP";
const GP_FLAG_LITTLE_ENDIAN: u8 = 0x01;
const GP_FLAG_EMPTY: u8 = 0x10;
const GP_ENVELOPE_XY: u8 = 1;

/// Parsed view over a GeoPackage Standard Binary (`GP`) geometry blob.
#[derive(Clone, Copy, Debug)]
pub(super) struct GpkgBinary<'a> {
    pub is_empty: bool,
    /// Optional `[minx, maxx, miny, maxy]` envelope parsed from the `GP` header.
    pub envelope_xy: Option<[f64; 4]>,
    /// Underlying OGC Well-Known Binary (WKB) payload slice.
    pub wkb: &'a [u8],
}

/// Parse a GeoPackage Standard Binary (`GP`) geometry blob into its header
/// fields and trailing WKB slice.
pub(super) fn parse_gpkg_binary(blob: &[u8]) -> Result<GpkgBinary<'_>, GpkgError> {
    if blob.len() < 8 {
        return Err(GpkgError::InvalidFormat(
            "GeoPackage geometry blob shorter than 8-byte GP header".to_owned(),
        ));
    }
    if blob[0..2] != GP_MAGIC {
        return Err(GpkgError::InvalidFormat(
            "GeoPackage geometry blob missing 'GP' magic header".to_owned(),
        ));
    }
    let _version = blob[2];
    let flags = blob[3];
    let little_endian = (flags & GP_FLAG_LITTLE_ENDIAN) != 0;
    let is_empty = (flags & GP_FLAG_EMPTY) != 0;
    let env_indicator = (flags >> 1) & 0x07;
    let env_f64_count: usize = match env_indicator {
        0 => 0,
        1 => 4,
        2 | 3 => 6,
        4 => 8,
        other => {
            return Err(GpkgError::InvalidFormat(format!(
                "invalid GeoPackage binary envelope indicator: {other}"
            )));
        }
    };
    // Bytes 4..8 carry `srs_id` (validated as present by the `blob.len() < 8` check).
    let env_bytes = env_f64_count * 8;
    let wkb_offset = 8 + env_bytes;
    if blob.len() < wkb_offset {
        return Err(GpkgError::InvalidFormat(
            "GeoPackage geometry blob truncated inside GP envelope".to_owned(),
        ));
    }
    let envelope_xy = if env_f64_count >= 4 {
        let read_f64 = |idx: usize| {
            let start = 8 + idx * 8;
            let mut arr = [0u8; 8];
            arr.copy_from_slice(&blob[start..start + 8]);
            if little_endian {
                f64::from_le_bytes(arr)
            } else {
                f64::from_be_bytes(arr)
            }
        };
        let minx = read_f64(0);
        let maxx = read_f64(1);
        let miny = read_f64(2);
        let maxy = read_f64(3);
        if minx.is_finite() && maxx.is_finite() && miny.is_finite() && maxy.is_finite() {
            Some([minx, maxx, miny, maxy])
        } else {
            None
        }
    } else {
        None
    };

    Ok(GpkgBinary {
        is_empty,
        envelope_xy,
        wkb: &blob[wkb_offset..],
    })
}

/// Encode a WGS84 [`GeoJsonGeometry`] into a GeoPackage Standard Binary (`GP`)
/// blob projected into `crs`, tagged with `srs_id`, and carrying a little-endian
/// XY envelope `[minx, maxx, miny, maxy]`.
///
/// Returns `(blob, [minx, maxx, miny, maxy])`.
pub(super) fn encode_gpkg_binary(
    geom: &GeoJsonGeometry,
    srs_id: i32,
    crs: &CrsSpec,
) -> Result<(Vec<u8>, Option<[f64; 4]>), GpkgError> {
    let wkb = encode_wkb_with_crs(geom, crs)?;
    let raw_bbox = wkb_raw_bbox(&wkb)?;
    let (flags, env_xy) = match raw_bbox {
        Some([min_x, min_y, max_x, max_y]) => (
            GP_FLAG_LITTLE_ENDIAN | (GP_ENVELOPE_XY << 1),
            Some([min_x, max_x, min_y, max_y]),
        ),
        None => (GP_FLAG_LITTLE_ENDIAN | GP_FLAG_EMPTY, None),
    };
    let cap = 8 + if env_xy.is_some() { 32 } else { 0 } + wkb.len();
    let mut out = Vec::with_capacity(cap);
    out.extend_from_slice(&GP_MAGIC);
    out.push(0u8); // GeoPackage binary version 0
    out.push(flags);
    out.extend_from_slice(&srs_id.to_le_bytes());
    if let Some([minx, maxx, miny, maxy]) = env_xy {
        out.extend_from_slice(&minx.to_le_bytes());
        out.extend_from_slice(&maxx.to_le_bytes());
        out.extend_from_slice(&miny.to_le_bytes());
        out.extend_from_slice(&maxy.to_le_bytes());
    }
    out.extend_from_slice(&wkb);
    Ok((out, env_xy))
}

/// Extract `[minx, maxx, miny, maxy]` from a GeoPackage `GP` blob, preferring
/// the embedded header envelope and falling back to a single-pass WKB scan.
pub(super) fn gpkg_blob_envelope_xy(blob: &[u8]) -> Option<[f64; 4]> {
    let parsed = parse_gpkg_binary(blob).ok()?;
    if parsed.is_empty {
        return None;
    }
    if let Some(env) = parsed.envelope_xy {
        return Some(env);
    }
    let [min_x, min_y, max_x, max_y] = wkb_raw_bbox(parsed.wkb).ok()??;
    Some([min_x, max_x, min_y, max_y])
}

fn gpkg_blob_is_empty(blob: &[u8]) -> bool {
    let Ok(parsed) = parse_gpkg_binary(blob) else {
        return true;
    };
    if parsed.is_empty {
        return true;
    }
    if parsed.envelope_xy.is_some() {
        return false;
    }
    wkb_raw_bbox(parsed.wkb).ok().flatten().is_none()
}

/// Register the 5 standard OGC GeoPackage `gpkg_rtree_index` SQLite scalar
/// functions (`ST_IsEmpty`, `ST_MinX`, `ST_MaxX`, `ST_MinY`, `ST_MaxY`) on
/// `conn` so QGIS-compatible R-Tree insert/update/delete triggers execute
/// natively in pure Rust.
pub fn register_gpkg_rtree_functions(conn: &Connection) -> rusqlite::Result<()> {
    let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;

    conn.create_scalar_function("ST_IsEmpty", 1, flags, |ctx| {
        let empty = match ctx.get_raw(0) {
            ValueRef::Null => true,
            ValueRef::Blob(b) => gpkg_blob_is_empty(b),
            _ => true,
        };
        Ok(i64::from(empty))
    })?;

    for (name, idx) in [
        ("ST_MinX", 0usize),
        ("ST_MaxX", 1usize),
        ("ST_MinY", 2usize),
        ("ST_MaxY", 3usize),
    ] {
        conn.create_scalar_function(name, 1, flags, move |ctx| {
            let coord = match ctx.get_raw(0) {
                ValueRef::Blob(b) => gpkg_blob_envelope_xy(b).map(|env| env[idx]),
                _ => None,
            };
            Ok(coord)
        })?;
    }

    Ok(())
}
