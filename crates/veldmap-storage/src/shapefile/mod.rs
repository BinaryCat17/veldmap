//! Pure-Rust read-only ESRI Shapefile (`.shp` + `.dbf` + `.prj` + `.cpg` +
//! `.shx`) reader targeting [`veldmap_core::geo::FeatureTable`] and
//! [`veldmap_core::geo::CrsSpec`].

mod encoding;
mod rings;

use std::fs::File;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};

use dbase::{FieldInfo, FieldType, FieldValue, Record};
use shapefile::Shape;
use thiserror::Error;
use veldmap_core::geo::{
    AttributeType, AttributeValue, ColumnSchema, CrsError, CrsSpec, FeatureTable,
    FeatureTableBuilder, FeatureTableError, GeoJsonGeometry, GeoPoint,
};

use crate::read_regular_file_utf8_limited;

use encoding::resolve_dbf_encoding;
use rings::assemble_shapefile_polygons;

/// Default maximum `.shp` or `.dbf` file size (`256 MiB`) enforced before read.
pub const MAX_SHAPEFILE_BYTES: u64 = 256 * 1024 * 1024;

/// Default maximum feature count loaded from a Shapefile.
pub const MAX_SHAPEFILE_FEATURES: usize = 250_000;

/// Maximum `.prj` / `.cpg` sidecar text size (`64 KiB`).
const MAX_SIDECAR_TEXT_BYTES: u64 = 64 * 1024;

/// Errors produced while reading ESRI Shapefiles.
#[derive(Debug, Error)]
pub enum ShapefileError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Shapefile decode error: {0}")]
    Shapefile(#[from] shapefile::Error),
    #[error("dBASE (.dbf) decode error: {0}")]
    Dbase(#[from] dbase::Error),
    #[error("CRS error: {0}")]
    Crs(#[from] CrsError),
    #[error("feature table error: {0}")]
    Table(#[from] FeatureTableError),
    #[error("Shapefile component '{path}' exceeds {limit_bytes} B limit")]
    FileTooLarge { path: String, limit_bytes: u64 },
    #[error("Shapefile exceeds safety limit: {0}")]
    LimitExceeded(String),
    #[error("missing .prj sidecar for non-WGS84 Shapefile extent {bbox:?}; provide a CRS override")]
    MissingCrs { bbox: [f64; 4] },
    #[error("invalid Shapefile structure: {0}")]
    InvalidFormat(String),
}

/// Configuration and safety guardrails for [`read_shapefile`].
#[derive(Clone, Debug)]
pub struct ShapefileReadOptions {
    /// Optional caller-supplied CRS override (ignoring `.prj` sidecar).
    pub crs_override: Option<CrsSpec>,
    /// Maximum byte size enforced on `.shp` and `.dbf` files
    /// (default: [`MAX_SHAPEFILE_BYTES`]).
    pub max_file_bytes: u64,
    /// Maximum feature count loaded (default: [`MAX_SHAPEFILE_FEATURES`]).
    pub max_features: usize,
}

impl Default for ShapefileReadOptions {
    fn default() -> Self {
        Self {
            crs_override: None,
            max_file_bytes: MAX_SHAPEFILE_BYTES,
            max_features: MAX_SHAPEFILE_FEATURES,
        }
    }
}

/// Read an ESRI Shapefile (`.shp`, with optional `.dbf`, `.shx`, `.prj`, and
/// `.cpg` sidecars discovered case-insensitively) into a spatially indexed
/// WGS84 [`FeatureTable`].
pub fn read_shapefile(
    shp_path: &Path,
    options: &ShapefileReadOptions,
) -> Result<FeatureTable, ShapefileError> {
    check_file_size(shp_path, options.max_file_bytes)?;

    // Open .shp (attaching .shx index when present and valid).
    let mut shape_reader = if let Some(shx_path) = find_sidecar(shp_path, "shx")
        && check_file_size(&shx_path, options.max_file_bytes).is_ok()
        && let Ok(shx_file) = File::open(&shx_path)
    {
        let shp_file = BufReader::new(File::open(shp_path)?);
        match shapefile::ShapeReader::with_shx(shp_file, BufReader::new(shx_file)) {
            Ok(reader) => reader,
            Err(_) => shapefile::ShapeReader::new(BufReader::new(File::open(shp_path)?))?,
        }
    } else {
        shapefile::ShapeReader::new(BufReader::new(File::open(shp_path)?))?
    };

    // Resolve CRS: caller override -> .prj WKT -> WGS84-bounds heuristic.
    let header = shape_reader.header();
    let header_bbox = [
        header.bbox.min.x,
        header.bbox.min.y,
        header.bbox.max.x,
        header.bbox.max.y,
    ];
    let source_crs = resolve_shapefile_crs(shp_path, header_bbox, options.crs_override.as_ref())?;

    // Optional .cpg + .dbf sidecar.
    let cpg_text = find_sidecar(shp_path, "cpg")
        .and_then(|p| read_regular_file_utf8_limited(&p, MAX_SIDECAR_TEXT_BYTES).ok());
    let dbf_path = find_sidecar(shp_path, "dbf");

    let mut dbf_reader = if let Some(ref dbf) = dbf_path {
        check_file_size(dbf, options.max_file_bytes)?;
        let ldid = read_dbf_ldid_byte(dbf)?;
        let enc = resolve_dbf_encoding(cpg_text.as_deref(), ldid);
        let reader = dbase::ReaderBuilder::new()
            .with_encoding(enc.into_dbase())
            .open(dbf)?;
        Some(reader)
    } else {
        None
    };

    let field_infos: Vec<FieldInfo> = dbf_reader
        .as_ref()
        .map(|r| r.fields().to_vec())
        .unwrap_or_default();
    let schema = build_dbf_schema(&field_infos);
    let layer_name = shp_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("shapefile");

    let mut builder =
        FeatureTableBuilder::new(source_crs.clone(), schema.clone())?.with_layer_name(layer_name);

    // Stream shapes and DBF records in lockstep up to `max_features`.
    let mut dbf_iter = dbf_reader.as_mut().map(|r| r.iter_records_as::<Record>());
    let mut row_idx = 0usize;
    for shape_res in shape_reader.iter_shapes() {
        row_idx += 1;
        if row_idx > options.max_features {
            return Err(ShapefileError::LimitExceeded(format!(
                "shapefile '{}' exceeds max_features limit ({})",
                shp_path.display(),
                options.max_features
            )));
        }

        let shape = shape_res?;
        let geom = convert_shape(shape, &source_crs)?;

        let mut values = Vec::with_capacity(schema.len());
        let mut display_name: Option<String> = None;
        let mut explicit_id: Option<String> = None;

        if let Some(ref mut iter) = dbf_iter {
            let record_opt = iter.next().transpose()?;
            for (field_info, col_schema) in field_infos.iter().zip(&schema) {
                let raw_val = record_opt
                    .as_ref()
                    .and_then(|rec| rec.get(field_info.name()));
                let val = raw_val
                    .map(|fv| dbf_value_to_attribute(fv, col_schema.data_type))
                    .unwrap_or(AttributeValue::Null);

                let col_lower = col_schema.name.to_ascii_lowercase();
                if explicit_id.is_none() && col_lower == "id" && !val.is_null() {
                    let s = val.format_display();
                    if !s.trim().is_empty() {
                        explicit_id = Some(s);
                    }
                }
                if display_name.is_none()
                    && matches!(col_lower.as_str(), "name" | "title" | "label")
                    && let Some(s) = val.as_str().map(str::trim).filter(|s| !s.is_empty())
                {
                    display_name = Some(s.to_owned());
                }
                values.push(val);
            }
        }

        let id = explicit_id.or_else(|| Some(row_idx.to_string()));
        builder.push_row(id, display_name, geom, values)?;
    }

    Ok(builder.finish())
}

fn check_file_size(path: &Path, limit_bytes: u64) -> Result<(), ShapefileError> {
    let meta = std::fs::metadata(path)?;
    if !meta.is_file() {
        return Err(ShapefileError::InvalidFormat(format!(
            "'{}' is not a regular file",
            path.display()
        )));
    }
    if meta.len() > limit_bytes {
        return Err(ShapefileError::FileTooLarge {
            path: path.display().to_string(),
            limit_bytes,
        });
    }
    Ok(())
}

/// Locate a sidecar file (`prj`, `dbf`, `cpg`, `shx`) next to `shp_path`
/// case-insensitively on both case-sensitive (Linux) and case-insensitive
/// filesystems.
fn find_sidecar(shp_path: &Path, ext_lower: &str) -> Option<PathBuf> {
    for candidate_ext in [ext_lower.to_owned(), ext_lower.to_ascii_uppercase()] {
        let cand = shp_path.with_extension(candidate_ext);
        if cand.is_file() {
            return Some(cand);
        }
    }
    let parent = shp_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let stem = shp_path.file_stem()?.to_string_lossy();
    let entries = std::fs::read_dir(parent).ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let matches_stem = p
            .file_stem()
            .is_some_and(|s| s.to_string_lossy().eq_ignore_ascii_case(&stem));
        let matches_ext = p
            .extension()
            .is_some_and(|e| e.to_string_lossy().eq_ignore_ascii_case(ext_lower));
        if matches_stem && matches_ext {
            return Some(p);
        }
    }
    None
}

fn read_dbf_ldid_byte(dbf_path: &Path) -> Result<Option<u8>, ShapefileError> {
    let mut file = File::open(dbf_path)?;
    let mut header = [0u8; 32];
    match file.read_exact(&mut header) {
        Ok(()) => Ok((header[29] != 0).then_some(header[29])),
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => Ok(None),
        Err(err) => Err(ShapefileError::Io(err)),
    }
}

fn resolve_shapefile_crs(
    shp_path: &Path,
    header_bbox: [f64; 4],
    crs_override: Option<&CrsSpec>,
) -> Result<CrsSpec, ShapefileError> {
    if let Some(crs) = crs_override {
        return Ok(crs.clone());
    }
    if let Some(prj_path) = find_sidecar(shp_path, "prj") {
        let prj_text = read_regular_file_utf8_limited(&prj_path, MAX_SIDECAR_TEXT_BYTES)
            .map_err(|e| ShapefileError::InvalidFormat(format!("failed to read .prj: {e}")))?;
        return CrsSpec::from_wkt(&prj_text).map_err(ShapefileError::Crs);
    }
    let [xmin, ymin, xmax, ymax] = header_bbox;
    let looks_wgs84 = xmin.is_finite()
        && ymin.is_finite()
        && xmax.is_finite()
        && ymax.is_finite()
        && xmin >= -180.5
        && xmax <= 180.5
        && ymin >= -90.5
        && ymax <= 90.5;
    if looks_wgs84 {
        Ok(CrsSpec::wgs84())
    } else {
        Err(ShapefileError::MissingCrs { bbox: header_bbox })
    }
}

fn build_dbf_schema(fields: &[FieldInfo]) -> Vec<ColumnSchema> {
    let mut seen = std::collections::HashSet::with_capacity(fields.len());
    let mut out = Vec::with_capacity(fields.len());
    for info in fields {
        let base = info.name().trim();
        let base = if base.is_empty() { "col" } else { base };
        let mut name = base.to_owned();
        if !seen.insert(name.clone()) {
            let mut n = 2usize;
            loop {
                let cand = format!("{base}_{n}");
                if seen.insert(cand.clone()) {
                    name = cand;
                    break;
                }
                n += 1;
            }
        }
        let data_type = match info.field_type() {
            FieldType::Logical => AttributeType::Bool,
            FieldType::Integer => AttributeType::Int,
            FieldType::Numeric => {
                // `dbase::FieldInfo` stores decimal places internally; use Float for
                // Numeric fields so fractional values are never truncated.
                AttributeType::Float
            }
            FieldType::Float | FieldType::Double | FieldType::Currency => AttributeType::Float,
            FieldType::Date => AttributeType::Date,
            FieldType::DateTime => AttributeType::DateTime,
            FieldType::Character | FieldType::Memo => AttributeType::Text,
        };
        out.push(ColumnSchema::new(name, data_type));
    }
    out
}

fn dbf_value_to_attribute(val: &FieldValue, target: AttributeType) -> AttributeValue {
    match val {
        FieldValue::Character(opt) => opt
            .as_ref()
            .map_or(AttributeValue::Null, |s| AttributeValue::Text(s.clone())),
        FieldValue::Memo(s) => {
            if s.is_empty() {
                AttributeValue::Null
            } else {
                AttributeValue::Text(s.clone())
            }
        }
        FieldValue::Logical(opt) => opt.map_or(AttributeValue::Null, AttributeValue::Bool),
        FieldValue::Integer(i) => match target {
            AttributeType::Float => AttributeValue::Float(f64::from(*i)),
            _ => AttributeValue::Int(i64::from(*i)),
        },
        FieldValue::Numeric(opt) => match opt {
            Some(f) if f.is_finite() => AttributeValue::Float(*f),
            _ => AttributeValue::Null,
        },
        FieldValue::Float(opt) => match opt {
            Some(f) if f.is_finite() => AttributeValue::Float(f64::from(*f)),
            _ => AttributeValue::Null,
        },
        FieldValue::Double(f) | FieldValue::Currency(f) => {
            if f.is_finite() {
                AttributeValue::Float(*f)
            } else {
                AttributeValue::Null
            }
        }
        FieldValue::Date(opt) => opt.map_or(AttributeValue::Null, |d| {
            AttributeValue::Date(format!("{:04}-{:02}-{:02}", d.year(), d.month(), d.day()))
        }),
        FieldValue::DateTime(dt) => {
            let d = dt.date();
            let t = dt.time();
            AttributeValue::DateTime(format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
                d.year(),
                d.month(),
                d.day(),
                t.hours(),
                t.minutes(),
                t.seconds()
            ))
        }
    }
}

fn project_xy(x: f64, y: f64, crs: &CrsSpec) -> Result<GeoPoint, ShapefileError> {
    crs.to_wgs84(x, y).ok_or_else(|| {
        ShapefileError::InvalidFormat(format!(
            "coordinate ({x}, {y}) cannot be reprojected from CRS '{}'",
            crs.label()
        ))
    })
}

fn convert_polyline_parts<P>(
    parts: &[Vec<P>],
    crs: &CrsSpec,
    xy: impl Fn(&P) -> (f64, f64),
) -> Result<Option<GeoJsonGeometry>, ShapefileError> {
    let mut lines: Vec<Vec<GeoPoint>> = Vec::with_capacity(parts.len());
    for part in parts {
        if part.len() < 2 {
            continue;
        }
        let mut pts = Vec::with_capacity(part.len());
        for p in part {
            let (x, y) = xy(p);
            pts.push(project_xy(x, y, crs)?);
        }
        lines.push(pts);
    }
    match lines.len() {
        0 => Ok(None),
        1 => Ok(lines.pop().map(GeoJsonGeometry::LineString)),
        _ => Ok(Some(GeoJsonGeometry::MultiLineString(lines))),
    }
}

fn convert_multipoint<P>(
    points: &[P],
    crs: &CrsSpec,
    xy: impl Fn(&P) -> (f64, f64),
) -> Result<Option<GeoJsonGeometry>, ShapefileError> {
    if points.is_empty() {
        return Ok(None);
    }
    let mut out = Vec::with_capacity(points.len());
    for p in points {
        let (x, y) = xy(p);
        out.push(project_xy(x, y, crs)?);
    }
    Ok(Some(GeoJsonGeometry::MultiPoint(out)))
}

fn convert_polygon_rings<P>(
    rings_in: &[shapefile::PolygonRing<P>],
    crs: &CrsSpec,
    xy: impl Fn(&P) -> (f64, f64),
) -> Result<Option<GeoJsonGeometry>, ShapefileError> {
    let raw_rings: Vec<Vec<(f64, f64)>> = rings_in
        .iter()
        .map(|ring| ring.points().iter().map(&xy).collect())
        .collect();
    assemble_shapefile_polygons(raw_rings, crs)
}

fn convert_shape(shape: Shape, crs: &CrsSpec) -> Result<Option<GeoJsonGeometry>, ShapefileError> {
    match shape {
        Shape::NullShape => Ok(None),
        Shape::Point(p) => Ok(Some(GeoJsonGeometry::Point(project_xy(p.x, p.y, crs)?))),
        Shape::PointM(p) => Ok(Some(GeoJsonGeometry::Point(project_xy(p.x, p.y, crs)?))),
        Shape::PointZ(p) => Ok(Some(GeoJsonGeometry::Point(project_xy(p.x, p.y, crs)?))),
        Shape::Multipoint(mp) => convert_multipoint(mp.points(), crs, |p| (p.x, p.y)),
        Shape::MultipointM(mp) => convert_multipoint(mp.points(), crs, |p| (p.x, p.y)),
        Shape::MultipointZ(mp) => convert_multipoint(mp.points(), crs, |p| (p.x, p.y)),
        Shape::Polyline(pl) => convert_polyline_parts(pl.parts(), crs, |p| (p.x, p.y)),
        Shape::PolylineM(pl) => convert_polyline_parts(pl.parts(), crs, |p| (p.x, p.y)),
        Shape::PolylineZ(pl) => convert_polyline_parts(pl.parts(), crs, |p| (p.x, p.y)),
        Shape::Polygon(pg) => convert_polygon_rings(pg.rings(), crs, |p| (p.x, p.y)),
        Shape::PolygonM(pg) => convert_polygon_rings(pg.rings(), crs, |p| (p.x, p.y)),
        Shape::PolygonZ(pg) => convert_polygon_rings(pg.rings(), crs, |p| (p.x, p.y)),
        Shape::Multipatch(_) => Err(ShapefileError::InvalidFormat(
            "3D Multipatch Shapefiles are not supported".to_owned(),
        )),
    }
}

#[cfg(test)]
#[path = "shapefile_tests.rs"]
mod tests;
