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

use std::borrow::Cow;
use std::io::{Seek, SeekFrom, Write};

use flate2::Compression as FlateCompression;
use flate2::write::ZlibEncoder;
use veldmap_core::geo::ExportCrs;

use crate::RasterError;

use super::raw_decode::apply_floating_point_predictor_row_f32;
use super::tag_ids::{
    COMPRESSION_DEFLATE, COMPRESSION_NONE, COMPRESSION_ZSTD, PREDICTOR_FLOATING_POINT,
    PREDICTOR_NONE, TIFF_VERSION_CLASSIC,
};
use super::writer_tags::build_ifd_tags;

pub use super::georef::geokeys::GeoTiffRasterType;

/// Hard upper bound on strip count (`1,048,576` strips = 8 MiB for
/// `StripOffsets` + `StripByteCounts`), preventing pathological upfront
/// allocation on degenerate `rows_per_strip = 1` dimensions.
const MAX_CLASSIC_TIFF_STRIPS: u32 = 1_048_576;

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
    pub(super) const fn tiff_code(self) -> u16 {
        match self {
            Self::Deflate => COMPRESSION_DEFLATE,
            Self::Zstd => COMPRESSION_ZSTD,
            Self::None => COMPRESSION_NONE,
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
        if self.nodata.is_some_and(f32::is_infinite) {
            return Err(RasterError::Encode(
                "GeoTIFF GDAL_NODATA cannot be infinite (use NaN or a finite sentinel)".to_string(),
            ));
        }
        if !self.crs.is_geotiff_exportable() {
            return Err(RasterError::Encode(format!(
                "GeoTIFF export requires a standard EPSG code, explicit datum/TM GeoKeys, or companion WKT (CRS '{}' has none)",
                self.crs.label()
            )));
        }
        let strip_count = self.strip_count();
        if strip_count > MAX_CLASSIC_TIFF_STRIPS {
            return Err(RasterError::Encode(format!(
                "GeoTIFF strip count ({strip_count}) exceeds Classic TIFF limit ({MAX_CLASSIC_TIFF_STRIPS})"
            )));
        }
        let raw_bytes = u64::from(self.width)
            .saturating_mul(u64::from(self.height))
            .saturating_mul(4);
        let strip_table_bytes = u64::from(strip_count).saturating_mul(8);
        if self.compression == GeoTiffCompression::None
            && raw_bytes.saturating_add(strip_table_bytes) > u64::from(u32::MAX) - 65_536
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

    pub(super) const fn effective_predictor(&self) -> u16 {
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
        let version = TIFF_VERSION_CLASSIC.to_le_bytes();
        let header: [u8; 8] = [b'I', b'I', version[0], version[1], 0, 0, 0, 0];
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

        self.encode_strip_raw(pixels, expected_rows as usize)?;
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

    fn encode_strip_raw(&mut self, pixels: &[f32], rows: usize) -> Result<(), RasterError> {
        let width = self.spec.width as usize;
        let row_bytes = width
            .checked_mul(4)
            .ok_or_else(|| RasterError::Encode("strip row byte count overflow".to_string()))?;
        let strip_bytes = rows
            .checked_mul(row_bytes)
            .ok_or_else(|| RasterError::Encode("strip byte count overflow".to_string()))?;
        self.raw_buf.clear();
        self.raw_buf.reserve(strip_bytes);

        if self.spec.effective_predictor() == PREDICTOR_FLOATING_POINT {
            self.predictor_row_buf.resize(row_bytes, 0);
            for row in 0..rows {
                let src = &pixels[row * width..(row + 1) * width];
                apply_floating_point_predictor_row_f32(src, &mut self.predictor_row_buf);
                self.raw_buf.extend_from_slice(&self.predictor_row_buf);
            }
        } else {
            for &sample in pixels {
                self.raw_buf.extend_from_slice(&sample.to_le_bytes());
            }
        }
        Ok(())
    }
}

fn compress_strip(
    raw: &[u8],
    compression: GeoTiffCompression,
) -> Result<Cow<'_, [u8]>, RasterError> {
    match compression {
        GeoTiffCompression::None => Ok(Cow::Borrowed(raw)),
        GeoTiffCompression::Deflate => {
            let mut encoder = ZlibEncoder::new(Vec::new(), FlateCompression::default());
            encoder.write_all(raw).map_err(|e| {
                RasterError::Encode(format!("Deflate strip compression failed: {e}"))
            })?;
            encoder
                .finish()
                .map(Cow::Owned)
                .map_err(|e| RasterError::Encode(format!("Deflate strip finish failed: {e}")))
        }
        GeoTiffCompression::Zstd => zstd::bulk::compress(raw, 3)
            .map(Cow::Owned)
            .map_err(|e| RasterError::Encode(format!("ZSTD strip compression failed: {e}"))),
    }
}

#[cfg(test)]
#[path = "writer_tests.rs"]
mod tests;
