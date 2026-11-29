//! Native streaming Classic Little-Endian striped 1-band Float32 GeoTIFF writer.
//!
//! Writes spec-compliant GeoTIFF 1.0/1.1 files with zero dependency on the
//! `tiff` crate (which remains strictly dev/`test-support`-only):
//! - 1-band `R32Float` (`BitsPerSample = 32`, `SampleFormat = 3`,
//!   `Photometric = 1` MinIsBlack, `PlanarConfiguration = 1`).
//! - Default `Compression = 8` (Adobe Deflate, RFC 1950 zlib stream) with
//!   `Predictor = 3` (TIFF floating-point byte-lane shuffle + horizontal
//!   differencing) for maximum GIS interoperability (GDAL, QGIS, ArcGIS,
//!   `rasterio`), plus optional `Zstd` (`Compression = 50000`) and
//!   uncompressed (`Compression = 1`).
//! - Explicit `GTRasterTypeGeoKey` (`1025`: `PixelIsArea` or `PixelIsPoint`),
//!   north-up `ModelPixelScaleTag` + `ModelTiepointTag` or rotated/sheared
//!   `ModelTransformationTag` (`34264`), `GDAL_NODATA` (`42113`), optional
//!   `GDAL_METADATA` (`42112`), and full [`ExportCrs`] GeoKey encoding
//!   (including user-defined Transverse Mercator parameters for non-EPSG
//!   regional CRS such as MSK-61).
//! - Checked Classic TIFF `u32` offset/length bounds (`<= u32::MAX`) at every
//!   strip, tag payload, and IFD write so malformed 4 GiB+ Classic TIFFs are
//!   rejected cleanly instead of silently wrapping.

use std::io::{Seek, SeekFrom, Write};

use flate2::Compression as FlateCompression;
use flate2::write::ZlibEncoder;
use veldmap_core::geo::{Datum, ExportCrs, US_SURVEY_FOOT_M};

use crate::RasterError;

use super::tag_ids::{
    TAG_BITS_PER_SAMPLE, TAG_COMPRESSION, TAG_GDAL_METADATA, TAG_GDAL_NODATA, TAG_GEO_ASCII_PARAMS,
    TAG_GEO_DOUBLE_PARAMS, TAG_GEO_KEY_DIRECTORY, TAG_IMAGE_DESCRIPTION, TAG_IMAGE_LENGTH,
    TAG_IMAGE_WIDTH, TAG_MODEL_PIXEL_SCALE, TAG_MODEL_TIEPOINT, TAG_MODEL_TRANSFORMATION,
    TAG_PHOTOMETRIC, TAG_PLANAR_CONFIG, TAG_PREDICTOR, TAG_ROWS_PER_STRIP, TAG_SAMPLE_FORMAT,
    TAG_SAMPLES_PER_PIXEL, TAG_SOFTWARE, TAG_STRIP_BYTE_COUNTS, TAG_STRIP_OFFSETS,
};

const TIFF_TYPE_ASCII: u16 = 2;
const TIFF_TYPE_SHORT: u16 = 3;
const TIFF_TYPE_LONG: u16 = 4;
const TIFF_TYPE_DOUBLE: u16 = 12;

const COMPRESSION_NONE: u16 = 1;
const COMPRESSION_DEFLATE: u16 = 8;
const COMPRESSION_ZSTD: u16 = 50000;

const PREDICTOR_NONE: u16 = 1;
const PREDICTOR_FLOATING_POINT: u16 = 3;

const PHOTOMETRIC_MIN_IS_BLACK: u16 = 1;
const PLANAR_CHUNKY: u16 = 1;
const SAMPLE_FORMAT_IEEE_FP: u16 = 3;

const GEOKEY_MODEL_TYPE: u16 = 1024;
const GEOKEY_RASTER_TYPE: u16 = 1025;
const GEOKEY_GEOGRAPHIC_TYPE: u16 = 2048;
const GEOKEY_GEOG_CITATION: u16 = 2049;
const GEOKEY_GEOG_GEODETIC_DATUM: u16 = 2050;
const GEOKEY_GEOG_ELLIPSOID: u16 = 2056;
const GEOKEY_GEOG_SEMI_MAJOR_AXIS: u16 = 2057;
const GEOKEY_GEOG_INV_FLATTENING: u16 = 2059;
const GEOKEY_GEOG_TOWGS84: u16 = 2062;
const GEOKEY_PROJECTED_CS_TYPE: u16 = 3072;
const GEOKEY_PCS_CITATION: u16 = 3073;
const GEOKEY_PROJ_COORD_TRANS: u16 = 3075;
const GEOKEY_PROJ_LINEAR_UNITS: u16 = 3076;
const GEOKEY_PROJ_LINEAR_UNIT_SIZE: u16 = 3077;
const GEOKEY_PROJ_NAT_ORIGIN_LONG: u16 = 3080;
const GEOKEY_PROJ_NAT_ORIGIN_LAT: u16 = 3081;
const GEOKEY_PROJ_FALSE_EASTING: u16 = 3082;
const GEOKEY_PROJ_FALSE_NORTHING: u16 = 3083;
const GEOKEY_PROJ_SCALE_AT_NAT_ORIGIN: u16 = 3092;

const MODEL_TYPE_PROJECTED: u16 = 1;
const MODEL_TYPE_GEOGRAPHIC: u16 = 2;
const GEOKEY_USER_DEFINED: u16 = 32767;
const CT_TRANSVERSE_MERCATOR: u16 = 1;
const EPSG_WGS84_GEOGRAPHIC: u16 = 4326;
const EPSG_UNIT_METRE: u16 = 9001;
const EPSG_UNIT_FOOT: u16 = 9002;
const EPSG_UNIT_US_SURVEY_FOOT: u16 = 9003;
const EPSG_UNIT_KILOMETRE: u16 = 9036;

/// Default strip height (in rows) for exported Float32 GeoTIFFs.
pub const DEFAULT_GEOTIFF_ROWS_PER_STRIP: u32 = 64;

/// Compression codec for exported Float32 GeoTIFFs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GeoTiffCompression {
    /// Adobe Deflate (`Compression = 8`, RFC 1950 zlib stream). Maximum
    /// interoperability across GDAL, QGIS, ArcGIS, and `rasterio`.
    #[default]
    Deflate,
    /// Zstandard (`Compression = 50000`). Faster and smaller in modern GDAL/QGIS.
    Zstd,
    /// Uncompressed raw IEEE-754 little-endian Float32 strips (`Compression = 1`).
    None,
}

impl GeoTiffCompression {
    const fn tiff_code(self) -> u16 {
        match self {
            Self::Deflate => COMPRESSION_DEFLATE,
            Self::Zstd => COMPRESSION_ZSTD,
            Self::None => COMPRESSION_NONE,
        }
    }
}

/// GeoTIFF `GTRasterTypeGeoKey` (`1025`) pixel reference convention.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GeoTiffRasterType {
    /// Pixel `(0, 0)` represents the top-left corner of the top-left pixel cell (`1`).
    #[default]
    PixelIsArea,
    /// Pixel `(0, 0)` represents the center of the top-left pixel cell (`2`).
    PixelIsPoint,
}

impl GeoTiffRasterType {
    const fn geokey_code(self) -> u16 {
        match self {
            Self::PixelIsArea => 1,
            Self::PixelIsPoint => 2,
        }
    }

    const fn half_pixel_shift(self) -> f64 {
        match self {
            Self::PixelIsArea => 0.0,
            Self::PixelIsPoint => 0.5,
        }
    }
}

/// Complete specification for a 1-band striped Float32 GeoTIFF file.
#[derive(Clone, Debug, PartialEq)]
pub struct Float32GeoTiffSpec {
    /// Raster width in pixels (`>= 1`).
    pub width: u32,
    /// Raster height in pixels (`>= 1`).
    pub height: u32,
    /// Rows per strip (`>= 1`; clamped to `height` internally).
    pub rows_per_strip: u32,
    /// Strip compression codec (defaults to [`GeoTiffCompression::Deflate`]).
    pub compression: GeoTiffCompression,
    /// Whether to apply TIFF `Predictor = 3` (floating-point byte-lane shuffle +
    /// horizontal differencing) when compression is enabled. Ignored for
    /// [`GeoTiffCompression::None`].
    pub use_predictor3: bool,
    /// Pixel coordinate convention emitted in `GTRasterTypeGeoKey` (`1025`).
    pub raster_type: GeoTiffRasterType,
    /// Top-left `PixelIsArea` pixel-to-CRS affine transform:
    /// `x = a[0]*i + a[1]*j + a[2]`, `y = a[3]*i + a[4]*j + a[5]`.
    ///
    /// When [`Self::raster_type`] is [`GeoTiffRasterType::PixelIsPoint`], the
    /// writer automatically shifts the stored origin by `+0.5` pixel so readers
    /// recover this exact pixel-area transform.
    pub pixel_affine: [f64; 6],
    /// CRS provenance encoded into GeoKeys (`34735`–`34737`).
    pub crs: ExportCrs,
    /// Optional `GDAL_NODATA` (`42113`) sentinel value (default `Some(f32::NAN)`
    /// encoded as `"nan"`).
    pub nodata: Option<f32>,
    /// Optional physical unit string written to `GDAL_METADATA` (`UNITTYPE`).
    pub units: Option<String>,
    /// Optional layer/band description written to `ImageDescription` (`270`)
    /// and `GDAL_METADATA` (`DESCRIPTION`).
    pub description: Option<String>,
}

impl Float32GeoTiffSpec {
    /// Validate spec invariants before opening the writer.
    fn validate(&self) -> Result<(), RasterError> {
        if self.width == 0 || self.height == 0 {
            return Err(RasterError::InvalidDimensions {
                width: self.width,
                height: self.height,
            });
        }
        if self.rows_per_strip == 0 {
            return Err(RasterError::Encode(
                "GeoTIFF rows_per_strip must be >= 1".to_string(),
            ));
        }
        if !self.pixel_affine.iter().all(|v| v.is_finite()) {
            return Err(RasterError::Encode(
                "GeoTIFF pixel_affine contains non-finite coefficients".to_string(),
            ));
        }
        let det = self.pixel_affine[0] * self.pixel_affine[4]
            - self.pixel_affine[1] * self.pixel_affine[3];
        if !det.is_finite() || det.abs() == 0.0 {
            return Err(RasterError::Encode(
                "GeoTIFF pixel_affine is degenerate (zero determinant)".to_string(),
            ));
        }
        let raw_bytes = u64::from(self.width)
            .saturating_mul(u64::from(self.height))
            .saturating_mul(4);
        if self.compression == GeoTiffCompression::None && raw_bytes > u64::from(u32::MAX) - 65_536
        {
            return Err(RasterError::Encode(format!(
                "uncompressed GeoTIFF ({raw_bytes} B) exceeds Classic TIFF 4 GiB offset limit"
            )));
        }
        Ok(())
    }

    /// Effective rows per strip clamped to `height`.
    pub fn effective_rows_per_strip(&self) -> u32 {
        self.rows_per_strip.min(self.height).max(1)
    }

    /// Total number of strips required for this raster.
    pub fn strip_count(&self) -> u32 {
        let rps = self.effective_rows_per_strip();
        self.height.div_ceil(rps)
    }

    /// Expected row count for 0-based `strip_index`.
    pub fn rows_in_strip(&self, strip_index: u32) -> Option<u32> {
        let rps = self.effective_rows_per_strip();
        let start_row = strip_index.checked_mul(rps)?;
        if start_row >= self.height {
            return None;
        }
        Some((self.height - start_row).min(rps))
    }

    const fn effective_predictor(&self) -> u16 {
        if self.use_predictor3 && !matches!(self.compression, GeoTiffCompression::None) {
            PREDICTOR_FLOATING_POINT
        } else {
            PREDICTOR_NONE
        }
    }
}

/// Streaming Classic Little-Endian striped 1-band Float32 GeoTIFF writer.
pub struct Float32GeoTiffWriter<W: Write + Seek> {
    writer: W,
    spec: Float32GeoTiffSpec,
    pos: u64,
    next_strip: u32,
    total_strips: u32,
    strip_offsets: Vec<u32>,
    strip_byte_counts: Vec<u32>,
    /// Reusable per-strip uncompressed payload buffer (row-encoded).
    raw_buf: Vec<u8>,
    /// Reusable per-row predictor scratch buffer.
    predictor_row_buf: Vec<u8>,
    /// Maximum allowable Classic TIFF byte position (defaults to `u32::MAX`,
    /// configurable in tests to verify overflow guarding without writing 4 GiB).
    max_file_offset: u64,
}

impl<W: Write + Seek> Float32GeoTiffWriter<W> {
    /// Start writing a new Float32 GeoTIFF to `writer`, emitting the 8-byte
    /// Classic Little-Endian TIFF header.
    pub fn new(mut writer: W, spec: Float32GeoTiffSpec) -> Result<Self, RasterError> {
        spec.validate()?;
        let total_strips = spec.strip_count();
        // Classic TIFF little-endian header: "II", magic 42, placeholder IFD offset 0.
        let header: [u8; 8] = [b'I', b'I', 42, 0, 0, 0, 0, 0];
        writer
            .write_all(&header)
            .map_err(|e| RasterError::Encode(format!("failed to write TIFF header: {e}")))?;

        Ok(Self {
            writer,
            spec,
            pos: 8,
            next_strip: 0,
            total_strips,
            strip_offsets: Vec::with_capacity(total_strips as usize),
            strip_byte_counts: Vec::with_capacity(total_strips as usize),
            raw_buf: Vec::new(),
            predictor_row_buf: Vec::new(),
            max_file_offset: u64::from(u32::MAX),
        })
    }

    #[cfg(test)]
    fn with_max_file_offset(mut self, limit: u64) -> Self {
        self.max_file_offset = limit.min(u64::from(u32::MAX));
        self
    }

    /// Borrow the active [`Float32GeoTiffSpec`].
    pub fn spec(&self) -> &Float32GeoTiffSpec {
        &self.spec
    }

    /// Write the next sequential strip of `rows * width` `f32` pixels.
    ///
    /// The final strip must contain exactly `(height - start_row) * width`
    /// samples. Strips must be written sequentially until all
    /// [`Float32GeoTiffSpec::strip_count`] strips have been emitted.
    pub fn write_strip(&mut self, pixels: &[f32]) -> Result<(), RasterError> {
        let Some(expected_rows) = self.spec.rows_in_strip(self.next_strip) else {
            return Err(RasterError::Encode(format!(
                "extra strip {} written past expected strip count {}",
                self.next_strip, self.total_strips
            )));
        };
        let expected_pixels = (expected_rows as usize)
            .checked_mul(self.spec.width as usize)
            .ok_or_else(|| RasterError::Encode("strip pixel count overflow".to_string()))?;
        if pixels.len() != expected_pixels {
            return Err(RasterError::Encode(format!(
                "strip {} length mismatch: got {} pixels, expected {} ({}x{})",
                self.next_strip,
                pixels.len(),
                expected_pixels,
                self.spec.width,
                expected_rows
            )));
        }

        self.encode_strip_raw(pixels, expected_rows as usize);
        let compressed = compress_strip(&self.raw_buf, self.spec.compression)?;

        let strip_offset = self.checked_u32_pos(self.pos, "strip offset")?;
        let strip_len = u32::try_from(compressed.len()).map_err(|_| {
            RasterError::Encode(format!(
                "compressed strip {} length ({} B) exceeds Classic TIFF u32 limit",
                self.next_strip,
                compressed.len()
            ))
        })?;
        let end_pos = self
            .pos
            .checked_add(u64::from(strip_len))
            .ok_or_else(|| RasterError::Encode("Classic TIFF position overflow".to_string()))?;
        self.checked_u32_pos(end_pos, "strip end offset")?;

        self.writer
            .write_all(&compressed)
            .map_err(|e| RasterError::Encode(format!("failed to write TIFF strip: {e}")))?;
        self.pos = end_pos;
        self.strip_offsets.push(strip_offset);
        self.strip_byte_counts.push(strip_len);
        self.next_strip += 1;
        Ok(())
    }

    /// Finalize the Classic TIFF file by emitting all out-of-line tag payloads,
    /// the sorted IFD directory, patching the header IFD offset, and flushing
    /// the underlying writer.
    pub fn finish(mut self) -> Result<W, RasterError> {
        if self.next_strip != self.total_strips {
            return Err(RasterError::Encode(format!(
                "incomplete GeoTIFF: wrote {} of {} strips",
                self.next_strip, self.total_strips
            )));
        }

        let tags = build_ifd_tags(&self.spec, &self.strip_offsets, &self.strip_byte_counts)?;

        // Write out-of-line tag payloads (> 4 bytes) word-aligned before the IFD.
        let mut resolved_entries: Vec<(u16, u16, u32, [u8; 4])> = Vec::with_capacity(tags.len());
        for tag in tags {
            if tag.payload.len() <= 4 {
                let mut inline = [0u8; 4];
                inline[..tag.payload.len()].copy_from_slice(&tag.payload);
                resolved_entries.push((tag.id, tag.field_type, tag.count, inline));
            } else {
                self.align_word()?;
                let offset = self.checked_u32_pos(self.pos, "tag payload offset")?;
                let end_pos = self
                    .pos
                    .checked_add(tag.payload.len() as u64)
                    .ok_or_else(|| {
                        RasterError::Encode("tag payload offset overflow".to_string())
                    })?;
                self.checked_u32_pos(end_pos, "tag payload end offset")?;
                self.writer.write_all(&tag.payload).map_err(|e| {
                    RasterError::Encode(format!("failed to write tag payload: {e}"))
                })?;
                self.pos = end_pos;
                resolved_entries.push((tag.id, tag.field_type, tag.count, offset.to_le_bytes()));
            }
        }

        // Write word-aligned Classic TIFF IFD.
        self.align_word()?;
        let ifd_offset = self.checked_u32_pos(self.pos, "IFD offset")?;
        let entry_count = u16::try_from(resolved_entries.len())
            .map_err(|_| RasterError::Encode("IFD entry count exceeds u16::MAX".to_string()))?;
        let ifd_bytes = 2u64 + u64::from(entry_count) * 12 + 4;
        let final_pos = self
            .pos
            .checked_add(ifd_bytes)
            .ok_or_else(|| RasterError::Encode("IFD end offset overflow".to_string()))?;
        self.checked_u32_pos(final_pos, "final file size")?;

        let mut ifd_buf = Vec::with_capacity(ifd_bytes as usize);
        ifd_buf.extend_from_slice(&entry_count.to_le_bytes());
        for (id, field_type, count, val_or_offset) in resolved_entries {
            ifd_buf.extend_from_slice(&id.to_le_bytes());
            ifd_buf.extend_from_slice(&field_type.to_le_bytes());
            ifd_buf.extend_from_slice(&count.to_le_bytes());
            ifd_buf.extend_from_slice(&val_or_offset);
        }
        // Next IFD offset = 0 (single-IFD file).
        ifd_buf.extend_from_slice(&0u32.to_le_bytes());

        self.writer
            .write_all(&ifd_buf)
            .map_err(|e| RasterError::Encode(format!("failed to write TIFF IFD: {e}")))?;
        self.pos = final_pos;

        // Patch bytes 4..8 with the IFD offset and flush.
        self.writer
            .seek(SeekFrom::Start(4))
            .map_err(|e| RasterError::Encode(format!("failed to seek TIFF header: {e}")))?;
        self.writer
            .write_all(&ifd_offset.to_le_bytes())
            .map_err(|e| RasterError::Encode(format!("failed to patch IFD offset: {e}")))?;
        self.writer
            .flush()
            .map_err(|e| RasterError::Encode(format!("failed to flush GeoTIFF: {e}")))?;

        Ok(self.writer)
    }

    fn align_word(&mut self) -> Result<(), RasterError> {
        if !self.pos.is_multiple_of(2) {
            let next = self
                .pos
                .checked_add(1)
                .ok_or_else(|| RasterError::Encode("file offset overflow".to_string()))?;
            self.checked_u32_pos(next, "word-alignment padding")?;
            self.writer
                .write_all(&[0u8])
                .map_err(|e| RasterError::Encode(format!("failed to write padding byte: {e}")))?;
            self.pos = next;
        }
        Ok(())
    }

    fn checked_u32_pos(&self, pos: u64, context: &str) -> Result<u32, RasterError> {
        if pos > self.max_file_offset {
            return Err(RasterError::Encode(format!(
                "GeoTIFF {context} ({pos} B) exceeds Classic TIFF 32-bit offset limit ({} B)",
                self.max_file_offset
            )));
        }
        u32::try_from(pos).map_err(|_| {
            RasterError::Encode(format!(
                "GeoTIFF {context} ({pos} B) exceeds Classic TIFF u32 limit"
            ))
        })
    }

    fn encode_strip_raw(&mut self, pixels: &[f32], rows: usize) {
        let width = self.spec.width as usize;
        let row_bytes = width * 4;
        self.raw_buf.clear();
        self.raw_buf.reserve(rows * row_bytes);

        if self.spec.effective_predictor() == PREDICTOR_FLOATING_POINT {
            self.predictor_row_buf.resize(row_bytes, 0);
            for row in 0..rows {
                let src = &pixels[row * width..(row + 1) * width];
                encode_predictor3_row_f32(src, &mut self.predictor_row_buf);
                self.raw_buf.extend_from_slice(&self.predictor_row_buf);
            }
        } else {
            for &sample in pixels {
                self.raw_buf.extend_from_slice(&sample.to_le_bytes());
            }
        }
    }
}

/// Forward TIFF Technical Note 3 (`Predictor = 3`) floating-point encoding for
/// a single 1-band `f32` row:
/// 1. Shuffle `width` big-endian `f32` values into 4 contiguous byte planes
///    (MSB plane first, LSB plane last).
/// 2. Apply continuous horizontal byte differencing across the entire row with
///    stride `SamplesPerPixel = 1`.
fn encode_predictor3_row_f32(src: &[f32], out: &mut [u8]) {
    let width = src.len();
    debug_assert_eq!(out.len(), width * 4);
    for (x, &val) in src.iter().enumerate() {
        let be = val.to_be_bytes();
        out[x] = be[0];
        out[width + x] = be[1];
        out[width * 2 + x] = be[2];
        out[width * 3 + x] = be[3];
    }
    // Reverse-pass in-place horizontal differencing (stride = 1).
    for i in (1..out.len()).rev() {
        out[i] = out[i].wrapping_sub(out[i - 1]);
    }
}

fn compress_strip(raw: &[u8], compression: GeoTiffCompression) -> Result<Vec<u8>, RasterError> {
    match compression {
        GeoTiffCompression::None => Ok(raw.to_vec()),
        GeoTiffCompression::Deflate => {
            let mut encoder = ZlibEncoder::new(Vec::new(), FlateCompression::default());
            encoder.write_all(raw).map_err(|e| {
                RasterError::Encode(format!("Deflate strip compression failed: {e}"))
            })?;
            encoder
                .finish()
                .map_err(|e| RasterError::Encode(format!("Deflate strip finish failed: {e}")))
        }
        GeoTiffCompression::Zstd => zstd::bulk::compress(raw, 3)
            .map_err(|e| RasterError::Encode(format!("ZSTD strip compression failed: {e}"))),
    }
}

struct IfdTag {
    id: u16,
    field_type: u16,
    count: u32,
    payload: Vec<u8>,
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

fn build_ifd_tags(
    spec: &Float32GeoTiffSpec,
    strip_offsets: &[u32],
    strip_byte_counts: &[u32],
) -> Result<Vec<IfdTag>, RasterError> {
    let mut tags = Vec::with_capacity(20);
    tags.push(IfdTag::long(TAG_IMAGE_WIDTH, spec.width));
    tags.push(IfdTag::long(TAG_IMAGE_LENGTH, spec.height));
    tags.push(IfdTag::short(TAG_BITS_PER_SAMPLE, 32));
    tags.push(IfdTag::short(TAG_COMPRESSION, spec.compression.tiff_code()));
    tags.push(IfdTag::short(TAG_PHOTOMETRIC, PHOTOMETRIC_MIN_IS_BLACK));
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
        ExportCrs::GeographicCustom { datum, label, wkt } => {
            items.push((GEOKEY_MODEL_TYPE, GeoKeyItem::Short(MODEL_TYPE_GEOGRAPHIC)));
            if wkt.is_some() && datum.is_wgs84() {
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
            } else {
                push_datum_geokeys(&mut items, datum);
            }
        }
    }

    // GeoTIFF requires GeoKeys sorted ascending by key ID.
    items.sort_by_key(|(id, _)| *id);

    let key_count = u16::try_from(items.len())
        .map_err(|_| RasterError::Encode("GeoKey count exceeds u16::MAX".to_string()))?;
    let mut directory = Vec::with_capacity(4 + items.len() * 4);
    // GeoTIFF KeyDirectoryVersion=1, KeyRevision=1, MinorRevision=0, NumberOfKeys.
    directory.extend_from_slice(&[1, 1, 0, key_count]);

    let mut doubles: Vec<f64> = Vec::new();
    let mut ascii = String::new();

    for (id, item) in items {
        match item {
            GeoKeyItem::Short(v) => {
                directory.extend_from_slice(&[id, 0, 1, v]);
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

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::Arc;

    use tiff::decoder::{Decoder, DecodingResult};
    use veldmap_core::budget::{DecodeBudgetTracker, MemoryBudget};
    use veldmap_core::geo::{CrsSpec, Frame, FrameExportGeoref, PULKOVO_1942, WGS84_DATUM};
    use veldmap_core::io::testing::MemoryByteSource;
    use veldmap_core::sync::CancelToken;
    use veldmap_core::tile::SourceFingerprint;

    use crate::pipeline::{
        ChunkCachePolicy, DecodeContext, PixelRect, RasterSource, RegionChunkValues,
        SharedChunkCache, frame_from_description, stream_spec_for_band,
    };
    use crate::tiff::TiffSource;

    use super::*;

    fn make_test_pixels(width: u32, height: u32) -> Vec<f32> {
        let mut out = Vec::with_capacity((width * height) as usize);
        for y in 0..height {
            for x in 0..width {
                if (x + y) % 17 == 0 {
                    out.push(f32::NAN);
                } else {
                    let v = -1.25 + (x as f32) * 0.03125 + (y as f32) * 0.125;
                    out.push(v);
                }
            }
        }
        out
    }

    fn write_all_strips(spec: Float32GeoTiffSpec, pixels: &[f32]) -> Vec<u8> {
        let mut writer =
            Float32GeoTiffWriter::new(Cursor::new(Vec::new()), spec.clone()).expect("writer new");
        let rps = spec.effective_rows_per_strip();
        let w = spec.width as usize;
        for strip_idx in 0..spec.strip_count() {
            let rows = spec.rows_in_strip(strip_idx).expect("rows") as usize;
            let start_row = (strip_idx * rps) as usize;
            let slice = &pixels[start_row * w..(start_row + rows) * w];
            writer.write_strip(slice).expect("write strip");
        }
        writer.finish().expect("finish").into_inner()
    }

    fn assert_pixels_equal(actual: &[f32], expected: &[f32]) {
        assert_eq!(actual.len(), expected.len());
        for (i, (&a, &b)) in actual.iter().zip(expected.iter()).enumerate() {
            if b.is_nan() {
                assert!(a.is_nan(), "pixel {i}: expected NaN, got {a}");
            } else {
                assert_eq!(
                    a.to_bits(),
                    b.to_bits(),
                    "pixel {i}: exact IEEE-754 mismatch ({a} vs {b})"
                );
            }
        }
    }

    fn read_via_tiff_source(bytes: &[u8]) -> (TiffSource, Vec<f32>) {
        let src: Arc<dyn veldmap_core::io::ByteSource> =
            Arc::new(MemoryByteSource::new(bytes.to_vec().into()));
        let budget = MemoryBudget::for_host_ram(1024 * 1024 * 1024);
        let cancel = CancelToken::new();
        let tiff = TiffSource::open(
            src,
            SourceFingerprint::from_digest([7u8; 32]),
            &budget,
            &cancel,
        )
        .expect("TiffSource::open");
        let desc = tiff.description();
        let sci_band = desc
            .bands
            .iter()
            .find(|b| b.pixel_format == veldmap_core::tile::PixelFormat::R32Float)
            .expect("scientific R32Float band");
        let spec = stream_spec_for_band(sci_band.band_key, sci_band.pixel_format);
        let chunk_cache = SharedChunkCache::new(64 * 1024 * 1024);
        let tracker = DecodeBudgetTracker::new(64 * 1024 * 1024);
        let ctx = DecodeContext::new(&chunk_cache, &tracker, &budget, &cancel);
        let plan = tiff
            .plan_region_chunks(spec, PixelRect::new(0, 0, desc.width, desc.height))
            .expect("plan_region_chunks");
        let mut out = vec![0.0_f32; (desc.width * desc.height) as usize];
        for entry in plan {
            let chunk = tiff
                .read_region_chunk(spec, entry.chunk_index, ChunkCachePolicy::ReadOnly, &ctx)
                .expect("read_region_chunk");
            let RegionChunkValues::ScalarF64(vals) = chunk.values else {
                panic!("expected ScalarF64 chunk");
            };
            for row in 0..chunk.rect.height {
                let dst_y = (chunk.rect.y0 + row) as usize;
                let dst_x = chunk.rect.x0 as usize;
                let rw = chunk.rect.width as usize;
                let src_row = &vals[(row as usize) * rw..(row as usize + 1) * rw];
                for (dx, &v) in src_row.iter().enumerate() {
                    out[dst_y * (desc.width as usize) + dst_x + dx] = v as f32;
                }
            }
        }
        (tiff, out)
    }

    fn read_via_external_tiff_crate_uncompressed(bytes: &[u8]) -> Vec<f32> {
        let mut decoder = Decoder::new(Cursor::new(bytes)).expect("tiff::Decoder::new");
        let res = decoder.read_image().expect("tiff::Decoder::read_image");
        match res {
            DecodingResult::F32(v) => v,
            other => panic!("expected DecodingResult::F32, got {other:?}"),
        }
    }

    fn verify_ifd_via_external_tiff_crate(
        bytes: &[u8],
        expected_w: u32,
        expected_h: u32,
        expected_compression: u16,
        expected_predictor: Option<u16>,
    ) {
        let mut decoder = Decoder::new(Cursor::new(bytes)).expect("tiff::Decoder::new");
        assert_eq!(
            decoder.dimensions().expect("dimensions"),
            (expected_w, expected_h)
        );
        let comp = decoder
            .get_tag_u32(tiff::tags::Tag::Compression)
            .expect("Compression tag");
        assert_eq!(comp, u32::from(expected_compression));
        let sf = decoder
            .get_tag_u32(tiff::tags::Tag::SampleFormat)
            .expect("SampleFormat tag");
        assert_eq!(sf, u32::from(SAMPLE_FORMAT_IEEE_FP));
        if let Some(pred) = expected_predictor {
            let actual_pred = decoder
                .get_tag_u32(tiff::tags::Tag::Predictor)
                .expect("Predictor tag");
            assert_eq!(actual_pred, u32::from(pred));
        }
        // Verify GeoKeyDirectoryTag (34735) is readable by external TIFF parser.
        let geokeys = decoder
            .get_tag_u32_vec(tiff::tags::Tag::Unknown(TAG_GEO_KEY_DIRECTORY))
            .expect("GeoKeyDirectoryTag");
        assert!(geokeys.len() >= 8 && geokeys[0] == 1 && geokeys[1] == 1);
    }

    #[test]
    fn round_trip_deflate_predictor3_utm_via_both_decoders() {
        let width = 37;
        let height = 29;
        let pixels = make_test_pixels(width, height);
        let affine = [10.0, 0.0, 500_000.0, 0.0, -10.0, 5_250_000.0];
        let spec = Float32GeoTiffSpec {
            width,
            height,
            rows_per_strip: 8,
            compression: GeoTiffCompression::Deflate,
            use_predictor3: true,
            raster_type: GeoTiffRasterType::PixelIsArea,
            pixel_affine: affine,
            crs: ExportCrs::ProjectedEpsg {
                code: 32637,
                label: "EPSG:32637".to_string(),
                wkt: None,
            },
            nodata: Some(f32::NAN),
            units: Some("index".to_string()),
            description: Some("NDVI".to_string()),
        };

        let bytes = write_all_strips(spec, &pixels);
        let (source, our_pixels) = read_via_tiff_source(&bytes);
        assert_pixels_equal(&our_pixels, &pixels);
        let desc = source.description();
        let sci_band = desc
            .bands
            .iter()
            .find(|b| b.pixel_format == veldmap_core::tile::PixelFormat::R32Float)
            .expect("R32Float band");
        assert_eq!(sci_band.name.as_deref(), Some("NDVI"));
        assert_eq!(sci_band.units.as_deref(), Some("index"));
        assert!(sci_band.nodata.is_some_and(f64::is_nan));

        let frame = frame_from_description(desc).expect("frame_from_description");
        let FrameExportGeoref::Affine {
            crs,
            pixel_affine: recovered_affine,
        } = frame.export_georef(width, height)
        else {
            panic!("expected Affine georef");
        };
        assert!(matches!(crs, ExportCrs::ProjectedEpsg { code: 32637, .. }));
        for (a, b) in recovered_affine.iter().zip(affine.iter()) {
            assert!((a - b).abs() < 1e-9, "affine mismatch: {a} vs {b}");
        }

        // Independent IFD & tag verification via dev-dependency `tiff` crate.
        verify_ifd_via_external_tiff_crate(
            &bytes,
            width,
            height,
            COMPRESSION_DEFLATE,
            Some(PREDICTOR_FLOATING_POINT),
        );
    }

    #[test]
    fn round_trip_zstd_and_uncompressed_modes() {
        let width = 23;
        let height = 19;
        let pixels = make_test_pixels(width, height);
        for (compression, use_predictor3) in [
            (GeoTiffCompression::Zstd, true),
            (GeoTiffCompression::None, false),
            (GeoTiffCompression::Deflate, false),
        ] {
            let spec = Float32GeoTiffSpec {
                width,
                height,
                rows_per_strip: 7,
                compression,
                use_predictor3,
                raster_type: GeoTiffRasterType::PixelIsArea,
                pixel_affine: [100.0, 0.0, 4_000_000.0, 0.0, -100.0, 6_000_000.0],
                crs: ExportCrs::ProjectedEpsg {
                    code: 3857,
                    label: "EPSG:3857".to_string(),
                    wkt: None,
                },
                nodata: Some(-9999.0),
                units: None,
                description: None,
            };
            let bytes = write_all_strips(spec, &pixels);
            let (source, our_pixels) = read_via_tiff_source(&bytes);
            assert_pixels_equal(&our_pixels, &pixels);
            let sci_band = source
                .description()
                .bands
                .iter()
                .find(|b| b.pixel_format == veldmap_core::tile::PixelFormat::R32Float)
                .expect("R32Float band");
            assert_eq!(sci_band.nodata, Some(-9999.0));
            // External `tiff` crate parses IFD tags for all codecs and decodes
            // uncompressed Float32 strips bit-identically (workspace `tiff`
            // has `default-features = false`, so Deflate/ZSTD pixel decode is
            // verified by `TiffSource` above).
            verify_ifd_via_external_tiff_crate(
                &bytes,
                width,
                height,
                compression.tiff_code(),
                (use_predictor3 && !matches!(compression, GeoTiffCompression::None))
                    .then_some(PREDICTOR_FLOATING_POINT),
            );
            if matches!(compression, GeoTiffCompression::None) {
                let ext_pixels = read_via_external_tiff_crate_uncompressed(&bytes);
                assert_pixels_equal(&ext_pixels, &pixels);
            }
        }
    }

    #[test]
    fn round_trip_rotated_affine_and_pixel_is_point() {
        let width = 16;
        let height = 12;
        let pixels = make_test_pixels(width, height);
        // Rotated 30-degree affine in UTM 37N.
        let cos30 = 30.0_f64.to_radians().cos();
        let sin30 = 30.0_f64.to_radians().sin();
        let affine = [
            10.0 * cos30,
            -10.0 * sin30,
            450_000.0,
            10.0 * sin30,
            -10.0 * cos30,
            5_100_000.0,
        ];
        for raster_type in [
            GeoTiffRasterType::PixelIsArea,
            GeoTiffRasterType::PixelIsPoint,
        ] {
            let spec = Float32GeoTiffSpec {
                width,
                height,
                rows_per_strip: 6,
                compression: GeoTiffCompression::Deflate,
                use_predictor3: true,
                raster_type,
                pixel_affine: affine,
                crs: ExportCrs::ProjectedEpsg {
                    code: 32637,
                    label: "EPSG:32637".to_string(),
                    wkt: None,
                },
                nodata: Some(f32::NAN),
                units: None,
                description: None,
            };
            let bytes = write_all_strips(spec, &pixels);
            let (source, our_pixels) = read_via_tiff_source(&bytes);
            assert_pixels_equal(&our_pixels, &pixels);
            let frame = frame_from_description(source.description()).expect("frame");
            let FrameExportGeoref::Affine {
                pixel_affine: recovered,
                ..
            } = frame.export_georef(width, height)
            else {
                panic!("expected Affine");
            };
            for (a, b) in recovered.iter().zip(affine.iter()) {
                assert!(
                    (a - b).abs() < 1e-8,
                    "{raster_type:?} rotated affine mismatch: {a} vs {b}"
                );
            }
        }
    }

    #[test]
    fn round_trip_msk61_pseudo_epsg_never_truncates_to_u16() {
        // MSK-61 Zone 1 has regional pseudo-EPSG 6336101 (> u16::MAX).
        let crs_spec = CrsSpec::from_epsg(6_336_101).expect("MSK-61 zone 1");
        let affine = [5.0, 0.0, 1_320_000.0, 0.0, -5.0, 480_000.0];
        let orig_frame = Frame::from_crs_pixel_affine(&crs_spec, affine, 16, 16).expect("frame");
        let FrameExportGeoref::Affine {
            crs: export_crs,
            pixel_affine,
        } = orig_frame.export_georef(16, 16)
        else {
            panic!("expected Affine");
        };
        assert!(
            matches!(export_crs, ExportCrs::ProjectedTransverseMercator { .. }),
            "MSK-61 must emit ProjectedTransverseMercator, got {export_crs:?}"
        );
        assert!(
            export_crs.companion_wkt().is_some(),
            "MSK-61 must provide companion .prj WKT"
        );

        let pixels = make_test_pixels(16, 16);
        let bytes = write_all_strips(
            Float32GeoTiffSpec {
                width: 16,
                height: 16,
                rows_per_strip: 8,
                compression: GeoTiffCompression::Deflate,
                use_predictor3: true,
                raster_type: GeoTiffRasterType::PixelIsArea,
                pixel_affine,
                crs: export_crs,
                nodata: Some(f32::NAN),
                units: None,
                description: None,
            },
            &pixels,
        );

        // Re-open without any sidecar .prj: embedded user-defined TM GeoKeys
        // must reproduce identical WGS84 coordinates to sub-millimetre accuracy.
        let (source, _) = read_via_tiff_source(&bytes);
        let reopened = frame_from_description(source.description()).expect("reopened frame");
        for &(fx, fy) in &[(0.0, 0.0), (0.5, 0.5), (1.0, 1.0), (0.25, 0.75)] {
            let (lat0, lon0) = orig_frame.geodetic(fx, fy);
            let (lat1, lon1) = reopened.geodetic(fx, fy);
            assert!(
                (lat0 - lat1).abs() < 1e-8 && (lon0 - lon1).abs() < 1e-8,
                "MSK-61 round-trip drift at ({fx},{fy}): ({lat0},{lon0}) vs ({lat1},{lon1})"
            );
        }
    }

    #[test]
    fn round_trip_geographic_wgs84_and_pulkovo42() {
        let width = 12;
        let height = 10;
        let pixels = make_test_pixels(width, height);
        let affine = [0.01, 0.0, 39.0, 0.0, -0.01, 47.5];

        for (crs, expected_code) in [
            (
                ExportCrs::GeographicEpsg {
                    code: 4326,
                    datum: WGS84_DATUM,
                    label: "EPSG:4326".to_string(),
                    wkt: None,
                },
                Some(4326u16),
            ),
            (
                ExportCrs::GeographicEpsg {
                    code: 4284,
                    datum: PULKOVO_1942,
                    label: "EPSG:4284".to_string(),
                    wkt: None,
                },
                Some(4284u16),
            ),
        ] {
            let bytes = write_all_strips(
                Float32GeoTiffSpec {
                    width,
                    height,
                    rows_per_strip: 5,
                    compression: GeoTiffCompression::Deflate,
                    use_predictor3: true,
                    raster_type: GeoTiffRasterType::PixelIsArea,
                    pixel_affine: affine,
                    crs,
                    nodata: Some(f32::NAN),
                    units: None,
                    description: None,
                },
                &pixels,
            );
            let (source, our_pixels) = read_via_tiff_source(&bytes);
            assert_pixels_equal(&our_pixels, &pixels);
            let frame = frame_from_description(source.description()).expect("frame");
            let FrameExportGeoref::Affine {
                crs: recovered_crs,
                pixel_affine: recovered_affine,
            } = frame.export_georef(width, height)
            else {
                panic!("expected Affine");
            };
            match recovered_crs {
                ExportCrs::GeographicEpsg { code, .. } => assert_eq!(Some(code), expected_code),
                other => panic!("expected GeographicEpsg, got {other:?}"),
            }
            for (a, b) in recovered_affine.iter().zip(affine.iter()) {
                assert!((a - b).abs() < 1e-9, "geo affine mismatch: {a} vs {b}");
            }
        }
    }

    #[test]
    fn classic_tiff_u32_offset_overflow_rejected_cleanly() {
        let spec = Float32GeoTiffSpec {
            width: 16,
            height: 16,
            rows_per_strip: 8,
            compression: GeoTiffCompression::None,
            use_predictor3: false,
            raster_type: GeoTiffRasterType::PixelIsArea,
            pixel_affine: [1.0, 0.0, 0.0, 0.0, -1.0, 16.0],
            crs: ExportCrs::ProjectedEpsg {
                code: 3857,
                label: "EPSG:3857".to_string(),
                wkt: None,
            },
            nodata: Some(f32::NAN),
            units: None,
            description: None,
        };
        let mut writer = Float32GeoTiffWriter::new(Cursor::new(Vec::new()), spec)
            .expect("writer")
            .with_max_file_offset(256);
        let strip = vec![1.0_f32; 16 * 8];
        let err = writer
            .write_strip(&strip)
            .expect_err("must reject strip exceeding Classic TIFF u32 limit");
        assert!(
            matches!(err, RasterError::Encode(ref msg) if msg.contains("Classic TIFF")),
            "unexpected error: {err:?}"
        );
    }
}
