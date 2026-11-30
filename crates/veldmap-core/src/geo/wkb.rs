//! Pure-Rust OGC Simple Features / ISO SQL-MM / EWKB Well-Known Binary (WKB)
//! encoder and decoder.
//!
//! Supports 2D, Z, M, and ZM coordinates (both ISO `+1000/+2000/+3000` type
//! offsets and EWKB `0x8000_0000` / `0x4000_0000` / `0x2000_0000` flags) in
//! both little-endian (NDR) and big-endian (XDR) byte order, with optional
//! inline CRS transformation to/from WGS84 [`GeoPoint`] and single-pass
//! zero-allocation bounding-box extraction ([`wkb_raw_bbox`]).

use thiserror::Error;

use super::crs::CrsSpec;
use super::geojson::GeoJsonGeometry;
use super::shapes::{GeoPoint, Polygon, Ring, dedup_geo_ring};

/// Hard safety cap on total decoded coordinate vertices per WKB blob.
pub const MAX_WKB_COORDS: usize = 10_000_000;

/// Maximum recursion depth for nested WKB `Multi*` / `GeometryCollection` blobs.
pub const MAX_WKB_DEPTH: usize = 4;

const WKB_BIG_ENDIAN: u8 = 0;
const WKB_LITTLE_ENDIAN: u8 = 1;

const EWKB_Z_FLAG: u32 = 0x8000_0000;
const EWKB_M_FLAG: u32 = 0x4000_0000;
const EWKB_SRID_FLAG: u32 = 0x2000_0000;

const WKB_POINT: u32 = 1;
const WKB_LINESTRING: u32 = 2;
const WKB_POLYGON: u32 = 3;
const WKB_MULTIPOINT: u32 = 4;
const WKB_MULTILINESTRING: u32 = 5;
const WKB_MULTIPOLYGON: u32 = 6;
const WKB_GEOMETRYCOLLECTION: u32 = 7;

/// Errors produced while decoding or encoding Well-Known Binary (WKB) payloads.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum WkbError {
    #[error("unexpected end of WKB buffer")]
    Truncated,
    #[error("invalid WKB byte order tag: {0}")]
    InvalidByteOrder(u8),
    #[error("unsupported WKB geometry type code: {0}")]
    UnsupportedGeometryType(u32),
    #[error("WKB contains non-finite or unprojectable coordinate")]
    InvalidCoordinate,
    #[error("WKB exceeds safety limit: {0}")]
    LimitExceeded(String),
    #[error("WKB nesting depth exceeds maximum ({MAX_WKB_DEPTH})")]
    DepthExceeded,
}

#[derive(Clone, Copy, Debug)]
struct WkbCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
    coords_read: usize,
}

impl<'a> WkbCursor<'a> {
    const fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            pos: 0,
            coords_read: 0,
        }
    }

    const fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.pos)
    }

    fn read_u8(&mut self) -> Result<u8, WkbError> {
        let b = *self.bytes.get(self.pos).ok_or(WkbError::Truncated)?;
        self.pos += 1;
        Ok(b)
    }

    fn read_exact<const N: usize>(&mut self) -> Result<[u8; N], WkbError> {
        let end = self.pos.checked_add(N).ok_or(WkbError::Truncated)?;
        let slice = self.bytes.get(self.pos..end).ok_or(WkbError::Truncated)?;
        self.pos = end;
        let mut arr = [0u8; N];
        arr.copy_from_slice(slice);
        Ok(arr)
    }

    fn read_u32(&mut self, little_endian: bool) -> Result<u32, WkbError> {
        let arr = self.read_exact::<4>()?;
        Ok(if little_endian {
            u32::from_le_bytes(arr)
        } else {
            u32::from_be_bytes(arr)
        })
    }

    fn read_f64(&mut self, little_endian: bool) -> Result<f64, WkbError> {
        let arr = self.read_exact::<8>()?;
        Ok(if little_endian {
            f64::from_le_bytes(arr)
        } else {
            f64::from_be_bytes(arr)
        })
    }

    fn read_header(&mut self) -> Result<(bool, u32, usize), WkbError> {
        let byte_order = self.read_u8()?;
        let little_endian = match byte_order {
            WKB_BIG_ENDIAN => false,
            WKB_LITTLE_ENDIAN => true,
            other => return Err(WkbError::InvalidByteOrder(other)),
        };
        let raw_type = self.read_u32(little_endian)?;
        let has_ewkb_z = (raw_type & EWKB_Z_FLAG) != 0;
        let has_ewkb_m = (raw_type & EWKB_M_FLAG) != 0;
        let has_ewkb_srid = (raw_type & EWKB_SRID_FLAG) != 0;
        let masked = raw_type & !(EWKB_Z_FLAG | EWKB_M_FLAG | EWKB_SRID_FLAG);
        if has_ewkb_srid {
            let _srid = self.read_u32(little_endian)?;
        }
        let iso_dim = masked / 1000;
        let base_type = masked % 1000;
        let (has_iso_z, has_iso_m) = match iso_dim {
            0 => (false, false),
            1 => (true, false),
            2 => (false, true),
            3 => (true, true),
            _ => return Err(WkbError::UnsupportedGeometryType(raw_type)),
        };
        let dims = 2 + usize::from(has_ewkb_z || has_iso_z) + usize::from(has_ewkb_m || has_iso_m);
        Ok((little_endian, base_type, dims))
    }

    fn reserve_coord_budget(
        &mut self,
        count: usize,
        bytes_per_coord: usize,
    ) -> Result<(), WkbError> {
        let min_bytes = count
            .checked_mul(bytes_per_coord)
            .ok_or(WkbError::Truncated)?;
        if min_bytes > self.remaining() {
            return Err(WkbError::Truncated);
        }
        let next_total = self
            .coords_read
            .checked_add(count)
            .ok_or_else(|| WkbError::LimitExceeded("coordinate count overflow".to_string()))?;
        if next_total > MAX_WKB_COORDS {
            return Err(WkbError::LimitExceeded(format!(
                "coordinate count exceeds maximum {MAX_WKB_COORDS}"
            )));
        }
        self.coords_read = next_total;
        Ok(())
    }

    fn read_xy(&mut self, little_endian: bool, dims: usize) -> Result<(f64, f64), WkbError> {
        let x = self.read_f64(little_endian)?;
        let y = self.read_f64(little_endian)?;
        for _ in 2..dims {
            let _ = self.read_f64(little_endian)?;
        }
        Ok((x, y))
    }
}

/// Decode a WGS84 `(lon, lat)` WKB byte slice into a [`GeoJsonGeometry`].
///
/// Returns `Ok(None)` for valid WKB `EMPTY` geometries (such as `POINT(NaN NaN)`
/// or `LINESTRING EMPTY`).
pub fn decode_wkb(bytes: &[u8]) -> Result<Option<GeoJsonGeometry>, WkbError> {
    decode_wkb_with_transform(bytes, |lon, lat| {
        let pt = GeoPoint::new(lat, lon);
        pt.is_finite().then_some(pt)
    })
}

/// Decode a WKB byte slice whose coordinates are expressed in `crs`,
/// reprojecting every vertex directly into WGS84 [`GeoPoint`].
pub fn decode_wkb_with_crs(
    bytes: &[u8],
    crs: &CrsSpec,
) -> Result<Option<GeoJsonGeometry>, WkbError> {
    decode_wkb_with_transform(bytes, |x, y| crs.to_wgs84(x, y))
}

/// Decode a WKB byte slice while applying a caller-supplied `(x, y) -> GeoPoint`
/// coordinate transform.
pub fn decode_wkb_with_transform<F>(
    bytes: &[u8],
    mut transform: F,
) -> Result<Option<GeoJsonGeometry>, WkbError>
where
    F: FnMut(f64, f64) -> Option<GeoPoint>,
{
    let mut cursor = WkbCursor::new(bytes);
    decode_wkb_inner(&mut cursor, 0, &mut transform)
}

fn decode_wkb_inner<F>(
    cursor: &mut WkbCursor<'_>,
    depth: usize,
    transform: &mut F,
) -> Result<Option<GeoJsonGeometry>, WkbError>
where
    F: FnMut(f64, f64) -> Option<GeoPoint>,
{
    if depth > MAX_WKB_DEPTH {
        return Err(WkbError::DepthExceeded);
    }
    let (le, base_type, dims) = cursor.read_header()?;
    let coord_bytes = dims * 8;
    match base_type {
        WKB_POINT => {
            cursor.reserve_coord_budget(1, coord_bytes)?;
            let (x, y) = cursor.read_xy(le, dims)?;
            // OGC WKB encodes `POINT EMPTY` as `(NaN, NaN)`.
            if x.is_nan() && y.is_nan() {
                return Ok(None);
            }
            let pt = transform(x, y).ok_or(WkbError::InvalidCoordinate)?;
            Ok(Some(GeoJsonGeometry::Point(pt)))
        }
        WKB_LINESTRING => {
            let count = cursor.read_u32(le)? as usize;
            if count == 0 {
                return Ok(None);
            }
            cursor.reserve_coord_budget(count, coord_bytes)?;
            let mut pts = Vec::with_capacity(count);
            for _ in 0..count {
                let (x, y) = cursor.read_xy(le, dims)?;
                pts.push(transform(x, y).ok_or(WkbError::InvalidCoordinate)?);
            }
            Ok(Some(GeoJsonGeometry::LineString(pts)))
        }
        WKB_POLYGON => {
            let num_rings = cursor.read_u32(le)? as usize;
            if num_rings == 0 {
                return Ok(None);
            }
            // Each ring requires at least a 4-byte point count.
            if num_rings.saturating_mul(4) > cursor.remaining() {
                return Err(WkbError::Truncated);
            }
            let mut rings: Vec<Ring> = Vec::with_capacity(num_rings);
            for _ in 0..num_rings {
                let count = cursor.read_u32(le)? as usize;
                cursor.reserve_coord_budget(count, coord_bytes)?;
                let mut pts = Vec::with_capacity(count);
                for _ in 0..count {
                    let (x, y) = cursor.read_xy(le, dims)?;
                    pts.push(transform(x, y).ok_or(WkbError::InvalidCoordinate)?);
                }
                let deduped = dedup_geo_ring(&pts);
                if deduped.len() >= 3 {
                    rings.push(Ring { points: deduped });
                }
            }
            let mut iter = rings.into_iter();
            let Some(exterior) = iter.next() else {
                return Ok(None);
            };
            let holes: Vec<Ring> = iter.collect();
            Ok(Some(GeoJsonGeometry::Polygon(Polygon::with_holes(
                exterior, holes,
            ))))
        }
        WKB_MULTIPOINT => {
            let count = cursor.read_u32(le)? as usize;
            if count == 0 {
                return Ok(None);
            }
            // Minimum child WKB header is 5 bytes.
            if count.saturating_mul(5) > cursor.remaining() {
                return Err(WkbError::Truncated);
            }
            let mut pts = Vec::with_capacity(count);
            for _ in 0..count {
                if let Some(child) = decode_wkb_inner(cursor, depth + 1, transform)? {
                    match child {
                        GeoJsonGeometry::Point(p) => pts.push(p),
                        _ => return Err(WkbError::UnsupportedGeometryType(base_type)),
                    }
                }
            }
            Ok((!pts.is_empty()).then_some(GeoJsonGeometry::MultiPoint(pts)))
        }
        WKB_MULTILINESTRING => {
            let count = cursor.read_u32(le)? as usize;
            if count == 0 {
                return Ok(None);
            }
            if count.saturating_mul(5) > cursor.remaining() {
                return Err(WkbError::Truncated);
            }
            let mut lines = Vec::with_capacity(count);
            for _ in 0..count {
                if let Some(child) = decode_wkb_inner(cursor, depth + 1, transform)? {
                    match child {
                        GeoJsonGeometry::LineString(line) => lines.push(line),
                        _ => return Err(WkbError::UnsupportedGeometryType(base_type)),
                    }
                }
            }
            Ok((!lines.is_empty()).then_some(GeoJsonGeometry::MultiLineString(lines)))
        }
        WKB_MULTIPOLYGON => {
            let count = cursor.read_u32(le)? as usize;
            if count == 0 {
                return Ok(None);
            }
            if count.saturating_mul(5) > cursor.remaining() {
                return Err(WkbError::Truncated);
            }
            let mut polys = Vec::with_capacity(count);
            for _ in 0..count {
                if let Some(child) = decode_wkb_inner(cursor, depth + 1, transform)? {
                    match child {
                        GeoJsonGeometry::Polygon(p) => polys.push(p),
                        _ => return Err(WkbError::UnsupportedGeometryType(base_type)),
                    }
                }
            }
            Ok((!polys.is_empty()).then_some(GeoJsonGeometry::MultiPolygon(polys)))
        }
        WKB_GEOMETRYCOLLECTION => {
            let count = cursor.read_u32(le)? as usize;
            if count == 0 {
                return Ok(None);
            }
            if count.saturating_mul(5) > cursor.remaining() {
                return Err(WkbError::Truncated);
            }
            let mut members = Vec::with_capacity(count);
            for _ in 0..count {
                if let Some(child) = decode_wkb_inner(cursor, depth + 1, transform)? {
                    members.push(child);
                }
            }
            flatten_homogeneous_collection(members)
        }
        other => Err(WkbError::UnsupportedGeometryType(other)),
    }
}

fn flatten_homogeneous_collection(
    mut members: Vec<GeoJsonGeometry>,
) -> Result<Option<GeoJsonGeometry>, WkbError> {
    if members.is_empty() {
        return Ok(None);
    }
    if members.len() == 1 {
        return Ok(members.pop());
    }
    if members.iter().all(|g| {
        matches!(
            g,
            GeoJsonGeometry::Point(_) | GeoJsonGeometry::MultiPoint(_)
        )
    }) {
        let mut pts = Vec::new();
        for g in members {
            match g {
                GeoJsonGeometry::Point(p) => pts.push(p),
                GeoJsonGeometry::MultiPoint(ps) => pts.extend(ps),
                _ => {}
            }
        }
        return Ok(Some(GeoJsonGeometry::MultiPoint(pts)));
    }
    if members.iter().all(|g| {
        matches!(
            g,
            GeoJsonGeometry::LineString(_) | GeoJsonGeometry::MultiLineString(_)
        )
    }) {
        let mut lines = Vec::new();
        for g in members {
            match g {
                GeoJsonGeometry::LineString(l) => lines.push(l),
                GeoJsonGeometry::MultiLineString(ls) => lines.extend(ls),
                _ => {}
            }
        }
        return Ok(Some(GeoJsonGeometry::MultiLineString(lines)));
    }
    if members.iter().all(|g| {
        matches!(
            g,
            GeoJsonGeometry::Polygon(_) | GeoJsonGeometry::MultiPolygon(_)
        )
    }) {
        let mut polys = Vec::new();
        for g in members {
            match g {
                GeoJsonGeometry::Polygon(p) => polys.push(p),
                GeoJsonGeometry::MultiPolygon(ps) => polys.extend(ps),
                _ => {}
            }
        }
        return Ok(Some(GeoJsonGeometry::MultiPolygon(polys)));
    }
    Err(WkbError::UnsupportedGeometryType(WKB_GEOMETRYCOLLECTION))
}

/// Compute the raw 2D bounding box `[min_x, min_y, max_x, max_y]` of a WKB
/// payload in a single zero-allocation pass without reprojecting.
///
/// Returns `Ok(None)` for valid WKB `EMPTY` geometries.
pub fn wkb_raw_bbox(bytes: &[u8]) -> Result<Option<[f64; 4]>, WkbError> {
    let mut cursor = WkbCursor::new(bytes);
    let mut bbox: Option<[f64; 4]> = None;
    scan_wkb_bbox(&mut cursor, 0, &mut bbox)?;
    Ok(bbox)
}

fn extend_bbox(bbox: &mut Option<[f64; 4]>, x: f64, y: f64) {
    if !(x.is_finite() && y.is_finite()) {
        return;
    }
    match bbox {
        Some(b) => {
            b[0] = b[0].min(x);
            b[1] = b[1].min(y);
            b[2] = b[2].max(x);
            b[3] = b[3].max(y);
        }
        None => *bbox = Some([x, y, x, y]),
    }
}

fn scan_wkb_bbox(
    cursor: &mut WkbCursor<'_>,
    depth: usize,
    bbox: &mut Option<[f64; 4]>,
) -> Result<(), WkbError> {
    if depth > MAX_WKB_DEPTH {
        return Err(WkbError::DepthExceeded);
    }
    let (le, base_type, dims) = cursor.read_header()?;
    let coord_bytes = dims * 8;
    match base_type {
        WKB_POINT => {
            cursor.reserve_coord_budget(1, coord_bytes)?;
            let (x, y) = cursor.read_xy(le, dims)?;
            extend_bbox(bbox, x, y);
            Ok(())
        }
        WKB_LINESTRING => {
            let count = cursor.read_u32(le)? as usize;
            cursor.reserve_coord_budget(count, coord_bytes)?;
            for _ in 0..count {
                let (x, y) = cursor.read_xy(le, dims)?;
                extend_bbox(bbox, x, y);
            }
            Ok(())
        }
        WKB_POLYGON => {
            let num_rings = cursor.read_u32(le)? as usize;
            if num_rings.saturating_mul(4) > cursor.remaining() {
                return Err(WkbError::Truncated);
            }
            for _ in 0..num_rings {
                let count = cursor.read_u32(le)? as usize;
                cursor.reserve_coord_budget(count, coord_bytes)?;
                for _ in 0..count {
                    let (x, y) = cursor.read_xy(le, dims)?;
                    extend_bbox(bbox, x, y);
                }
            }
            Ok(())
        }
        WKB_MULTIPOINT | WKB_MULTILINESTRING | WKB_MULTIPOLYGON | WKB_GEOMETRYCOLLECTION => {
            let count = cursor.read_u32(le)? as usize;
            if count.saturating_mul(5) > cursor.remaining() {
                return Err(WkbError::Truncated);
            }
            for _ in 0..count {
                scan_wkb_bbox(cursor, depth + 1, bbox)?;
            }
            Ok(())
        }
        other => Err(WkbError::UnsupportedGeometryType(other)),
    }
}

/// Encode a WGS84 [`GeoJsonGeometry`] as standard 2D Little-Endian OGC WKB
/// (`(lon, lat)` vertex order).
pub fn encode_wkb(geom: &GeoJsonGeometry) -> Result<Vec<u8>, WkbError> {
    encode_wkb_with_transform(geom, |pt| pt.is_finite().then_some((pt.lon, pt.lat)))
}

/// Project a WGS84 [`GeoJsonGeometry`] into `crs` and encode it as standard 2D
/// Little-Endian OGC WKB.
pub fn encode_wkb_with_crs(geom: &GeoJsonGeometry, crs: &CrsSpec) -> Result<Vec<u8>, WkbError> {
    encode_wkb_with_transform(geom, |pt| crs.from_wgs84(pt))
}

/// Encode a [`GeoJsonGeometry`] as standard 2D Little-Endian OGC WKB while
/// transforming each [`GeoPoint`] into `(x, y)`.
pub fn encode_wkb_with_transform<F>(
    geom: &GeoJsonGeometry,
    mut transform: F,
) -> Result<Vec<u8>, WkbError>
where
    F: FnMut(GeoPoint) -> Option<(f64, f64)>,
{
    let mut out = Vec::new();
    write_wkb_geom(&mut out, geom, &mut transform)?;
    Ok(out)
}

fn write_header(out: &mut Vec<u8>, geom_type: u32) {
    out.push(WKB_LITTLE_ENDIAN);
    out.extend_from_slice(&geom_type.to_le_bytes());
}

fn write_u32(out: &mut Vec<u8>, v: usize) -> Result<(), WkbError> {
    let v32 = u32::try_from(v)
        .map_err(|_| WkbError::LimitExceeded("WKB part count exceeds u32::MAX".to_string()))?;
    out.extend_from_slice(&v32.to_le_bytes());
    Ok(())
}

fn write_xy<F>(out: &mut Vec<u8>, pt: GeoPoint, transform: &mut F) -> Result<(), WkbError>
where
    F: FnMut(GeoPoint) -> Option<(f64, f64)>,
{
    let (x, y) = transform(pt).ok_or(WkbError::InvalidCoordinate)?;
    if !(x.is_finite() && y.is_finite()) {
        return Err(WkbError::InvalidCoordinate);
    }
    out.extend_from_slice(&x.to_le_bytes());
    out.extend_from_slice(&y.to_le_bytes());
    Ok(())
}

fn write_ring<F>(out: &mut Vec<u8>, ring: &Ring, transform: &mut F) -> Result<(), WkbError>
where
    F: FnMut(GeoPoint) -> Option<(f64, f64)>,
{
    let deduped = dedup_geo_ring(&ring.points);
    if deduped.is_empty() {
        write_u32(out, 0)?;
        return Ok(());
    }
    // OGC WKB rings must repeat the first vertex as the closing vertex.
    write_u32(out, deduped.len() + 1)?;
    for &pt in &deduped {
        write_xy(out, pt, transform)?;
    }
    write_xy(out, deduped[0], transform)?;
    Ok(())
}

fn write_polygon_body<F>(
    out: &mut Vec<u8>,
    poly: &Polygon,
    transform: &mut F,
) -> Result<(), WkbError>
where
    F: FnMut(GeoPoint) -> Option<(f64, f64)>,
{
    write_header(out, WKB_POLYGON);
    if poly.exterior.points.is_empty() {
        write_u32(out, 0)?;
        return Ok(());
    }
    write_u32(out, 1 + poly.holes.len())?;
    write_ring(out, &poly.exterior, transform)?;
    for hole in &poly.holes {
        write_ring(out, hole, transform)?;
    }
    Ok(())
}

fn write_wkb_geom<F>(
    out: &mut Vec<u8>,
    geom: &GeoJsonGeometry,
    transform: &mut F,
) -> Result<(), WkbError>
where
    F: FnMut(GeoPoint) -> Option<(f64, f64)>,
{
    match geom {
        GeoJsonGeometry::Point(pt) => {
            write_header(out, WKB_POINT);
            write_xy(out, *pt, transform)?;
        }
        GeoJsonGeometry::LineString(pts) => {
            write_header(out, WKB_LINESTRING);
            write_u32(out, pts.len())?;
            for &pt in pts {
                write_xy(out, pt, transform)?;
            }
        }
        GeoJsonGeometry::Polygon(poly) => {
            write_polygon_body(out, poly, transform)?;
        }
        GeoJsonGeometry::MultiPoint(pts) => {
            write_header(out, WKB_MULTIPOINT);
            write_u32(out, pts.len())?;
            for &pt in pts {
                write_header(out, WKB_POINT);
                write_xy(out, pt, transform)?;
            }
        }
        GeoJsonGeometry::MultiLineString(lines) => {
            write_header(out, WKB_MULTILINESTRING);
            write_u32(out, lines.len())?;
            for line in lines {
                write_header(out, WKB_LINESTRING);
                write_u32(out, line.len())?;
                for &pt in line {
                    write_xy(out, pt, transform)?;
                }
            }
        }
        GeoJsonGeometry::MultiPolygon(polys) => {
            write_header(out, WKB_MULTIPOLYGON);
            write_u32(out, polys.len())?;
            for poly in polys {
                write_polygon_body(out, poly, transform)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "wkb_tests.rs"]
mod tests;
