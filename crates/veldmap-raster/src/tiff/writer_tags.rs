//! Classic TIFF IFD tag assembly, GeoTIFF GeoKey encoding (`34735`–`34737`),
//! and `GDAL_METADATA` (`42112`) XML formatting for [`super::Float32GeoTiffWriter`].

use veldmap_core::geo::{Datum, ExportCrs, US_SURVEY_FOOT_M};

use crate::RasterError;

use super::georef::geokeys::{
    CT_TRANSVERSE_MERCATOR, EPSG_ANGULAR_DEGREE, EPSG_UNIT_FOOT, EPSG_UNIT_KILOMETRE,
    EPSG_UNIT_METRE, EPSG_UNIT_US_SURVEY_FOOT, EPSG_WGS84_GEOGRAPHIC, GEOKEY_DIR_MINOR_REVISION,
    GEOKEY_DIR_REVISION, GEOKEY_DIR_VERSION, GEOKEY_GEOG_ANGULAR_UNITS, GEOKEY_GEOG_CITATION,
    GEOKEY_GEOG_ELLIPSOID, GEOKEY_GEOG_GEODETIC_DATUM, GEOKEY_GEOG_INV_FLATTENING,
    GEOKEY_GEOG_SEMI_MAJOR_AXIS, GEOKEY_GEOG_SEMI_MINOR_AXIS, GEOKEY_GEOG_TOWGS84,
    GEOKEY_GEOGRAPHIC_TYPE, GEOKEY_LOCATION_SHORT, GEOKEY_MODEL_TYPE, GEOKEY_PCS_CITATION,
    GEOKEY_PROJ_COORD_TRANS, GEOKEY_PROJ_FALSE_EASTING, GEOKEY_PROJ_FALSE_NORTHING,
    GEOKEY_PROJ_LINEAR_UNIT_SIZE, GEOKEY_PROJ_LINEAR_UNITS, GEOKEY_PROJ_NAT_ORIGIN_LAT,
    GEOKEY_PROJ_NAT_ORIGIN_LONG, GEOKEY_PROJ_SCALE_AT_NAT_ORIGIN, GEOKEY_PROJECTED_CS_TYPE,
    GEOKEY_PROJECTION, GEOKEY_RASTER_TYPE, GEOKEY_USER_DEFINED, GeoTiffRasterType,
    MODEL_TYPE_GEOGRAPHIC, MODEL_TYPE_PROJECTED,
};
use super::tag_ids::{
    PHOTOMETRIC_BLACK_IS_ZERO, PLANAR_CHUNKY, PREDICTOR_NONE, SAMPLE_FORMAT_IEEE_FP,
    TAG_BITS_PER_SAMPLE, TAG_COMPRESSION, TAG_GDAL_METADATA, TAG_GDAL_NODATA, TAG_GEO_ASCII_PARAMS,
    TAG_GEO_DOUBLE_PARAMS, TAG_GEO_KEY_DIRECTORY, TAG_IMAGE_DESCRIPTION, TAG_IMAGE_LENGTH,
    TAG_IMAGE_WIDTH, TAG_MODEL_PIXEL_SCALE, TAG_MODEL_TIEPOINT, TAG_MODEL_TRANSFORMATION,
    TAG_PHOTOMETRIC, TAG_PLANAR_CONFIG, TAG_PREDICTOR, TAG_ROWS_PER_STRIP, TAG_SAMPLE_FORMAT,
    TAG_SAMPLES_PER_PIXEL, TAG_SOFTWARE, TAG_STRIP_BYTE_COUNTS, TAG_STRIP_OFFSETS, TIFF_TYPE_ASCII,
    TIFF_TYPE_DOUBLE, TIFF_TYPE_LONG, TIFF_TYPE_SHORT,
};
use super::writer::Float32GeoTiffSpec;

pub(super) struct IfdTag {
    pub(super) id: u16,
    pub(super) field_type: u16,
    pub(super) count: u32,
    pub(super) payload: Vec<u8>,
}

impl IfdTag {
    fn short(id: u16, val: u16) -> Self {
        Self {
            id,
            field_type: TIFF_TYPE_SHORT,
            count: 1,
            payload: val.to_le_bytes().to_vec(),
        }
    }

    fn shorts(id: u16, vals: &[u16]) -> Result<Self, RasterError> {
        let count = u32::try_from(vals.len())
            .map_err(|_| RasterError::Encode(format!("tag {id} count overflow")))?;
        let mut payload = Vec::with_capacity(vals.len() * 2);
        for &v in vals {
            payload.extend_from_slice(&v.to_le_bytes());
        }
        Ok(Self {
            id,
            field_type: TIFF_TYPE_SHORT,
            count,
            payload,
        })
    }

    fn long(id: u16, val: u32) -> Self {
        Self {
            id,
            field_type: TIFF_TYPE_LONG,
            count: 1,
            payload: val.to_le_bytes().to_vec(),
        }
    }

    fn longs(id: u16, vals: &[u32]) -> Result<Self, RasterError> {
        let count = u32::try_from(vals.len())
            .map_err(|_| RasterError::Encode(format!("tag {id} count overflow")))?;
        let mut payload = Vec::with_capacity(vals.len() * 4);
        for &v in vals {
            payload.extend_from_slice(&v.to_le_bytes());
        }
        Ok(Self {
            id,
            field_type: TIFF_TYPE_LONG,
            count,
            payload,
        })
    }

    fn doubles(id: u16, vals: &[f64]) -> Result<Self, RasterError> {
        let count = u32::try_from(vals.len())
            .map_err(|_| RasterError::Encode(format!("tag {id} count overflow")))?;
        let mut payload = Vec::with_capacity(vals.len() * 8);
        for &v in vals {
            payload.extend_from_slice(&v.to_le_bytes());
        }
        Ok(Self {
            id,
            field_type: TIFF_TYPE_DOUBLE,
            count,
            payload,
        })
    }

    fn ascii(id: u16, text: &str) -> Result<Self, RasterError> {
        // TIFF ASCII tags must be NUL-terminated and contain no interior NULs.
        let mut payload: Vec<u8> = text.bytes().filter(|&b| b != 0).collect();
        payload.push(0);
        let count = u32::try_from(payload.len())
            .map_err(|_| RasterError::Encode(format!("ASCII tag {id} length overflow")))?;
        Ok(Self {
            id,
            field_type: TIFF_TYPE_ASCII,
            count,
            payload,
        })
    }
}

pub(super) fn build_ifd_tags(
    spec: &Float32GeoTiffSpec,
    strip_offsets: &[u32],
    strip_byte_counts: &[u32],
) -> Result<Vec<IfdTag>, RasterError> {
    let mut tags = Vec::with_capacity(20);
    tags.push(IfdTag::long(TAG_IMAGE_WIDTH, spec.width));
    tags.push(IfdTag::long(TAG_IMAGE_LENGTH, spec.height));
    tags.push(IfdTag::short(TAG_BITS_PER_SAMPLE, 32));
    tags.push(IfdTag::short(TAG_COMPRESSION, spec.compression.tiff_code()));
    tags.push(IfdTag::short(TAG_PHOTOMETRIC, PHOTOMETRIC_BLACK_IS_ZERO));
    if let Some(desc) = spec
        .description
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        tags.push(IfdTag::ascii(TAG_IMAGE_DESCRIPTION, desc)?);
    }
    tags.push(IfdTag::longs(TAG_STRIP_OFFSETS, strip_offsets)?);
    tags.push(IfdTag::short(TAG_SAMPLES_PER_PIXEL, 1));
    tags.push(IfdTag::long(
        TAG_ROWS_PER_STRIP,
        spec.effective_rows_per_strip(),
    ));
    tags.push(IfdTag::longs(TAG_STRIP_BYTE_COUNTS, strip_byte_counts)?);
    tags.push(IfdTag::short(TAG_PLANAR_CONFIG, PLANAR_CHUNKY));
    tags.push(IfdTag::ascii(TAG_SOFTWARE, "VeldMap")?);
    let predictor = spec.effective_predictor();
    if predictor != PREDICTOR_NONE {
        tags.push(IfdTag::short(TAG_PREDICTOR, predictor));
    }
    tags.push(IfdTag::short(TAG_SAMPLE_FORMAT, SAMPLE_FORMAT_IEEE_FP));

    // Georeference spatial transform tags: prefer ModelPixelScaleTag +
    // ModelTiepointTag for standard north-up axis-aligned affines, and emit
    // ModelTransformationTag (34264) for any rotated, sheared, or flipped grid.
    let a = spec.pixel_affine;
    let half = spec.raster_type.half_pixel_shift();
    let origin_x = a[2] + (a[0] + a[1]) * half;
    let origin_y = a[5] + (a[3] + a[4]) * half;
    let is_north_up_axial = a[1] == 0.0 && a[3] == 0.0 && a[0] > 0.0 && a[4] < 0.0;
    if is_north_up_axial {
        tags.push(IfdTag::doubles(TAG_MODEL_PIXEL_SCALE, &[a[0], -a[4], 0.0])?);
        tags.push(IfdTag::doubles(
            TAG_MODEL_TIEPOINT,
            &[0.0, 0.0, 0.0, origin_x, origin_y, 0.0],
        )?);
    } else {
        let matrix = [
            a[0], a[1], 0.0, origin_x, //
            a[3], a[4], 0.0, origin_y, //
            0.0, 0.0, 0.0, 0.0, //
            0.0, 0.0, 0.0, 1.0,
        ];
        tags.push(IfdTag::doubles(TAG_MODEL_TRANSFORMATION, &matrix)?);
    }

    // GeoKey directory (34735) + optional Double (34736) & ASCII (34737) params.
    let geokeys = build_geokeys(&spec.crs, spec.raster_type)?;
    tags.push(IfdTag::shorts(TAG_GEO_KEY_DIRECTORY, &geokeys.directory)?);
    if !geokeys.doubles.is_empty() {
        tags.push(IfdTag::doubles(TAG_GEO_DOUBLE_PARAMS, &geokeys.doubles)?);
    }
    if !geokeys.ascii.is_empty() {
        tags.push(IfdTag::ascii(TAG_GEO_ASCII_PARAMS, &geokeys.ascii)?);
    }

    // Optional GDAL_METADATA (42112) XML for band description & physical units.
    if let Some(xml) = build_gdal_metadata_xml(spec.description.as_deref(), spec.units.as_deref()) {
        tags.push(IfdTag::ascii(TAG_GDAL_METADATA, &xml)?);
    }

    // Optional GDAL_NODATA (42113) ASCII tag.
    if let Some(nodata) = spec.nodata {
        let text = if nodata.is_nan() {
            "nan".to_string()
        } else {
            format!("{nodata}")
        };
        tags.push(IfdTag::ascii(TAG_GDAL_NODATA, &text)?);
    }

    // Guarantee strictly ascending tag order as required by the TIFF 6.0 spec.
    tags.sort_by_key(|t| t.id);
    Ok(tags)
}

struct EncodedGeoKeys {
    directory: Vec<u16>,
    doubles: Vec<f64>,
    ascii: String,
}

enum GeoKeyItem {
    Short(u16),
    Doubles(Vec<f64>),
    Ascii(String),
}

fn push_datum_geokeys(items: &mut Vec<(u16, GeoKeyItem)>, datum: &Datum) {
    if datum.is_wgs84() {
        items.push((
            GEOKEY_GEOGRAPHIC_TYPE,
            GeoKeyItem::Short(EPSG_WGS84_GEOGRAPHIC),
        ));
        return;
    }
    items.push((
        GEOKEY_GEOGRAPHIC_TYPE,
        GeoKeyItem::Short(GEOKEY_USER_DEFINED),
    ));
    items.push((
        GEOKEY_GEOG_GEODETIC_DATUM,
        GeoKeyItem::Short(GEOKEY_USER_DEFINED),
    ));
    items.push((
        GEOKEY_GEOG_ANGULAR_UNITS,
        GeoKeyItem::Short(EPSG_ANGULAR_DEGREE),
    ));
    items.push((
        GEOKEY_GEOG_ELLIPSOID,
        GeoKeyItem::Short(GEOKEY_USER_DEFINED),
    ));
    items.push((
        GEOKEY_GEOG_SEMI_MAJOR_AXIS,
        GeoKeyItem::Doubles(vec![datum.ellipsoid.semi_major_m]),
    ));
    if datum.ellipsoid.flattening > 0.0 {
        items.push((
            GEOKEY_GEOG_INV_FLATTENING,
            GeoKeyItem::Doubles(vec![1.0 / datum.ellipsoid.flattening]),
        ));
    } else {
        // Spherical datum: emit SemiMinorAxis = SemiMajorAxis so GeoTIFF
        // readers reconstruct flattening = 0.0 instead of rejecting the ellipsoid.
        items.push((
            GEOKEY_GEOG_SEMI_MINOR_AXIS,
            GeoKeyItem::Doubles(vec![datum.ellipsoid.semi_major_m]),
        ));
    }
    let towgs84 = datum.to_towgs84();
    items.push((GEOKEY_GEOG_TOWGS84, GeoKeyItem::Doubles(towgs84.to_vec())));
}

fn push_linear_unit_geokeys(items: &mut Vec<(u16, GeoKeyItem)>, unit_to_metres: f64) {
    if (unit_to_metres - 1.0).abs() < 1e-12 {
        items.push((GEOKEY_PROJ_LINEAR_UNITS, GeoKeyItem::Short(EPSG_UNIT_METRE)));
    } else if (unit_to_metres - 0.3048).abs() < 1e-12 {
        items.push((GEOKEY_PROJ_LINEAR_UNITS, GeoKeyItem::Short(EPSG_UNIT_FOOT)));
    } else if (unit_to_metres - US_SURVEY_FOOT_M).abs() < 1e-12 {
        items.push((
            GEOKEY_PROJ_LINEAR_UNITS,
            GeoKeyItem::Short(EPSG_UNIT_US_SURVEY_FOOT),
        ));
    } else if (unit_to_metres - 1000.0).abs() < 1e-9 {
        items.push((
            GEOKEY_PROJ_LINEAR_UNITS,
            GeoKeyItem::Short(EPSG_UNIT_KILOMETRE),
        ));
    } else {
        items.push((
            GEOKEY_PROJ_LINEAR_UNITS,
            GeoKeyItem::Short(GEOKEY_USER_DEFINED),
        ));
        items.push((
            GEOKEY_PROJ_LINEAR_UNIT_SIZE,
            GeoKeyItem::Doubles(vec![unit_to_metres]),
        ));
    }
}

fn sanitize_geokey_ascii(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .filter(|&c| c.is_ascii() && c != '\0' && c != '|')
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "User-defined CRS".to_string()
    } else {
        trimmed.to_string()
    }
}

fn build_geokeys(
    crs: &ExportCrs,
    raster_type: GeoTiffRasterType,
) -> Result<EncodedGeoKeys, RasterError> {
    let mut items: Vec<(u16, GeoKeyItem)> = Vec::new();
    items.push((
        GEOKEY_RASTER_TYPE,
        GeoKeyItem::Short(raster_type.geokey_code()),
    ));

    match crs {
        ExportCrs::ProjectedEpsg { code, .. } => {
            items.push((GEOKEY_MODEL_TYPE, GeoKeyItem::Short(MODEL_TYPE_PROJECTED)));
            items.push((GEOKEY_PROJECTED_CS_TYPE, GeoKeyItem::Short(*code)));
        }
        ExportCrs::ProjectedTransverseMercator { system, label, .. } => {
            items.push((GEOKEY_MODEL_TYPE, GeoKeyItem::Short(MODEL_TYPE_PROJECTED)));
            push_datum_geokeys(&mut items, &system.datum);
            items.push((
                GEOKEY_PROJECTED_CS_TYPE,
                GeoKeyItem::Short(GEOKEY_USER_DEFINED),
            ));
            items.push((
                GEOKEY_PCS_CITATION,
                GeoKeyItem::Ascii(sanitize_geokey_ascii(label)),
            ));
            items.push((GEOKEY_PROJECTION, GeoKeyItem::Short(GEOKEY_USER_DEFINED)));
            items.push((
                GEOKEY_PROJ_COORD_TRANS,
                GeoKeyItem::Short(CT_TRANSVERSE_MERCATOR),
            ));
            let unit_m = if system.unit_to_metres.is_finite() && system.unit_to_metres > 0.0 {
                system.unit_to_metres
            } else {
                1.0
            };
            push_linear_unit_geokeys(&mut items, unit_m);
            items.push((
                GEOKEY_PROJ_NAT_ORIGIN_LONG,
                GeoKeyItem::Doubles(vec![system.central_meridian_deg]),
            ));
            items.push((
                GEOKEY_PROJ_NAT_ORIGIN_LAT,
                GeoKeyItem::Doubles(vec![system.origin_lat_deg]),
            ));
            items.push((
                GEOKEY_PROJ_FALSE_EASTING,
                GeoKeyItem::Doubles(vec![system.false_easting_m / unit_m]),
            ));
            items.push((
                GEOKEY_PROJ_FALSE_NORTHING,
                GeoKeyItem::Doubles(vec![system.false_northing_m / unit_m]),
            ));
            items.push((
                GEOKEY_PROJ_SCALE_AT_NAT_ORIGIN,
                GeoKeyItem::Doubles(vec![system.scale]),
            ));
        }
        ExportCrs::ProjectedUserDefined { label, .. } => {
            items.push((GEOKEY_MODEL_TYPE, GeoKeyItem::Short(MODEL_TYPE_PROJECTED)));
            items.push((
                GEOKEY_PROJECTED_CS_TYPE,
                GeoKeyItem::Short(GEOKEY_USER_DEFINED),
            ));
            items.push((
                GEOKEY_PCS_CITATION,
                GeoKeyItem::Ascii(sanitize_geokey_ascii(label)),
            ));
        }
        ExportCrs::GeographicEpsg { code, .. } => {
            items.push((GEOKEY_MODEL_TYPE, GeoKeyItem::Short(MODEL_TYPE_GEOGRAPHIC)));
            items.push((GEOKEY_GEOGRAPHIC_TYPE, GeoKeyItem::Short(*code)));
        }
        ExportCrs::GeographicCustom { datum, label, .. } => {
            items.push((GEOKEY_MODEL_TYPE, GeoKeyItem::Short(MODEL_TYPE_GEOGRAPHIC)));
            match datum {
                Some(d) if !d.is_wgs84() => {
                    push_datum_geokeys(&mut items, d);
                    items.push((
                        GEOKEY_GEOG_CITATION,
                        GeoKeyItem::Ascii(sanitize_geokey_ascii(label)),
                    ));
                }
                Some(d) if crs.companion_wkt().is_none() => {
                    push_datum_geokeys(&mut items, d);
                }
                _ => {
                    // Custom WKT geographic CRS without a bundled Helmert shift:
                    // emit User-Defined (32767) instead of EPSG:4326 so readers
                    // honor the companion `.prj` WKT sidecar.
                    items.push((
                        GEOKEY_GEOGRAPHIC_TYPE,
                        GeoKeyItem::Short(GEOKEY_USER_DEFINED),
                    ));
                    items.push((
                        GEOKEY_GEOG_CITATION,
                        GeoKeyItem::Ascii(sanitize_geokey_ascii(label)),
                    ));
                    items.push((
                        GEOKEY_GEOG_ANGULAR_UNITS,
                        GeoKeyItem::Short(EPSG_ANGULAR_DEGREE),
                    ));
                }
            }
        }
    }

    // GeoTIFF requires GeoKeys sorted ascending by key ID.
    items.sort_by_key(|(id, _)| *id);

    let key_count = u16::try_from(items.len())
        .map_err(|_| RasterError::Encode("GeoKey count exceeds u16::MAX".to_string()))?;
    let mut directory = Vec::with_capacity(4 + items.len() * 4);
    // GeoTIFF KeyDirectoryVersion=1, KeyRevision=1, MinorRevision=0, NumberOfKeys.
    directory.extend_from_slice(&[
        GEOKEY_DIR_VERSION,
        GEOKEY_DIR_REVISION,
        GEOKEY_DIR_MINOR_REVISION,
        key_count,
    ]);

    let mut doubles: Vec<f64> = Vec::new();
    let mut ascii = String::new();

    for (id, item) in items {
        match item {
            GeoKeyItem::Short(v) => {
                directory.extend_from_slice(&[id, GEOKEY_LOCATION_SHORT, 1, v]);
            }
            GeoKeyItem::Doubles(vals) => {
                let offset = u16::try_from(doubles.len()).map_err(|_| {
                    RasterError::Encode("GeoDoubleParams offset overflow".to_string())
                })?;
                let count = u16::try_from(vals.len()).map_err(|_| {
                    RasterError::Encode("GeoDoubleParams count overflow".to_string())
                })?;
                doubles.extend_from_slice(&vals);
                directory.extend_from_slice(&[id, TAG_GEO_DOUBLE_PARAMS, count, offset]);
            }
            GeoKeyItem::Ascii(s) => {
                let offset = u16::try_from(ascii.len()).map_err(|_| {
                    RasterError::Encode("GeoAsciiParams offset overflow".to_string())
                })?;
                // GeoTIFF ASCII convention appends `|` delimiter per entry.
                ascii.push_str(&s);
                ascii.push('|');
                let count = u16::try_from(s.len() + 1).map_err(|_| {
                    RasterError::Encode("GeoAsciiParams count overflow".to_string())
                })?;
                directory.extend_from_slice(&[id, TAG_GEO_ASCII_PARAMS, count, offset]);
            }
        }
    }

    Ok(EncodedGeoKeys {
        directory,
        doubles,
        ascii,
    })
}

fn escape_xml_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c if !c.is_control() || c == ' ' => out.push(c),
            _ => {}
        }
    }
    out
}

fn build_gdal_metadata_xml(description: Option<&str>, units: Option<&str>) -> Option<String> {
    let desc = description.map(str::trim).filter(|s| !s.is_empty());
    let units = units.map(str::trim).filter(|s| !s.is_empty());
    if desc.is_none() && units.is_none() {
        return None;
    }
    let mut xml = String::from("<GDALMetadata>");
    if let Some(d) = desc {
        xml.push_str("<Item name=\"DESCRIPTION\" sample=\"0\">");
        xml.push_str(&escape_xml_text(d));
        xml.push_str("</Item>");
    }
    if let Some(u) = units {
        xml.push_str("<Item name=\"UNITTYPE\" sample=\"0\">");
        xml.push_str(&escape_xml_text(u));
        xml.push_str("</Item>");
    }
    xml.push_str("</GDALMetadata>");
    Some(xml)
}
