//! GeoTIFF / BigTIFF / Cloud-Optimized GeoTIFF (COG) reader built over
//! positioned [`veldmap_core::io::ByteSource`].
//!
//! Uses a single-pass `ByteSource` Classic+BigTIFF IFD reader on open (caching
//! bounded per-IFD chunk offset/byte-count/table metadata) and executes all
//! chunk reads through the stateless direct raw-chunk decoder (`raw_decode/`),
//! supporting `PlanarConfiguration = 1 & 2`, `Palette` (`ColorMap`), 4-band
//! RGB+NIR (`ExtraSamples = 0`), `YCbCr`, `ZSTD`, `WebP`, `LZW`, `Deflate`,
//! `PackBits`, `JPEG` (`JPEGTables`), `Predictor = 2 & 3`, sync byte-range
//! planning for remote COG prefetch, and typed `Display`, `Scientific`
//! (`R32Float`/`R16Uint`), and `Categorical` (`R8Uint`/`R16Uint`) streams.

mod bands;
mod chunk_convert;
mod chunk_reader;
mod gdal_meta;
mod georef;
mod ifd;
mod open;
mod probe;
mod raw_decode;
mod region;
mod stretch;
mod tag_ids;
mod view;
mod writer;
mod writer_tags;
mod ycbcr;

use std::sync::Arc;

use veldmap_core::budget::MemoryBudget;
use veldmap_core::tile::{
    BandKey, DecodedTile, NodataOverride, PixelFormat, SourceFingerprint, SourceId, TileStreamSpec,
};

use crate::RasterError;
use crate::pipeline::{
    BandSample, BandStats, ByteRange, ChunkCachePolicy, DEFAULT_COALESCE_GAP_BYTES,
    DEFAULT_COALESCE_MAX_SPAN_BYTES, DISPLAY_STREAM_SPEC, DecodeContext, DirectRead,
    DisplayMapping, Grid, PixelRect, PrefetchPlan, PyramidMeta, RasterDescription, RasterSource,
    RegionChunk, RegionChunkPlan, SampleType, TileEmit, UintResampleMode, coalesce_byte_ranges,
    direct, lossless_r16u_nodata, pass, plan_direct, preferred_scientific_stream_spec,
    resolve_chunked_pyramid_plan, stream_spec_for_band,
};

use chunk_reader::{ChunkReadMode, TiffChunkReader};
use ifd::{CachedIfd, Photometric};
use probe::{sample_display_rgba, sample_indexed_band};
use region::{plan_tiff_region_chunks, read_tiff_region_chunk};
use stretch::{BandStatsCache, StretchCache, StretchRequest, pick_sample_chunks};
use view::{
    RawTiffAccess, TiffSourceView, find_ifd, needs_display_stretch, planes_for_stream,
    resolve_band_index, stretch_planes,
};

/// BigTIFF file header signatures (`version = 43`).
const BIG_MAGIC: [&[u8]; 2] = [b"II\x2b\x00", b"MM\x00\x2b"];

/// Classic TIFF file header signatures (`version = 42`).
const CLASSIC_MAGIC: [&[u8]; 2] = [b"II\x2a\x00", b"MM\x00\x2a"];

pub use open::read_tiff_datetime;
pub use writer::{
    DEFAULT_GEOTIFF_ROWS_PER_STRIP, Float32GeoTiffSpec, Float32GeoTiffWriter, GeoTiffCompression,
    GeoTiffRasterType,
};

/// Maximum number of IFD directories scanned during `open` to guard against
/// malformed or pathological multi-IFD files.
pub const MAX_IFDS: usize = 64;

/// Return whether `head` begins with a classic TIFF or BigTIFF signature.
pub fn has_tiff_magic(head: &[u8]) -> bool {
    CLASSIC_MAGIC.iter().any(|m| head.starts_with(m))
        || BIG_MAGIC.iter().any(|m| head.starts_with(m))
}

/// Thread-safe opened GeoTIFF/BigTIFF/COG source backed by a positioned
/// [`veldmap_core::io::ByteSource`] with cached per-IFD tables and stateless
/// direct raw-chunk decoding.
pub struct TiffSource {
    access: RawTiffAccess,
    fingerprint: SourceFingerprint,
    source_id: SourceId,
    description: RasterDescription,
    grid: Grid,
    ifds: Vec<CachedIfd>,
    nodata_f64: Option<f64>,
    per_band_nodata: Vec<Option<f64>>,
    stats_ifd: usize,
    budget_snapshot: MemoryBudget,
    stretch: StretchCache,
    band_stats: BandStatsCache,
}

impl TiffSource {
    /// Return the number of compatible reduced-resolution overviews discovered
    /// during [`Self::open`].
    #[cfg(any(test, feature = "test-support"))]
    pub fn overview_count(&self) -> usize {
        self.grid.overviews.len()
    }

    /// Return whether the base IFD uses tiled TIFF storage (`TileWidth`).
    #[cfg(any(test, feature = "test-support"))]
    pub fn is_tiled(&self) -> bool {
        self.base_ifd().tiled
    }

    fn sample_band_impl(
        &self,
        spec: TileStreamSpec,
        px: u32,
        py: u32,
        allow_remote_io: bool,
        allow_overview_fallback: bool,
        ctx: &DecodeContext<'_>,
    ) -> Result<BandSample, RasterError> {
        if px >= self.description.width || py >= self.description.height {
            return Ok(BandSample::Unavailable);
        }
        let view = self.source_view_with(ctx.nodata_override);
        if spec.band == BandKey::Display && spec.format == PixelFormat::Rgba8UnormSrgb {
            return sample_display_rgba(
                view,
                spec,
                (px, py),
                allow_remote_io,
                allow_overview_fallback,
                || self.display_mapping(ctx),
                ctx,
            );
        }
        if self.validate_stream_spec(spec).is_err() {
            return Ok(BandSample::Unavailable);
        }
        let BandKey::Index(band_u16) = spec.band else {
            return Ok(BandSample::Unavailable);
        };
        sample_indexed_band(
            view,
            spec,
            usize::from(band_u16),
            self.band_scale_offset(spec.band),
            (px, py),
            allow_remote_io,
            allow_overview_fallback,
            ctx,
        )
    }

    fn base_ifd(&self) -> &CachedIfd {
        &self.ifds[0]
    }

    fn stats_ifd_ref(&self) -> &CachedIfd {
        self.ifds
            .iter()
            .find(|i| i.image == self.stats_ifd)
            .unwrap_or(&self.ifds[0])
    }

    fn band_scale_offset(&self, band: BandKey) -> (f64, f64) {
        self.description
            .band_info(band)
            .map_or((1.0, 0.0), |info| (info.scale, info.offset))
    }

    fn stretch_request<'a>(&'a self, ctx: &'a DecodeContext<'_>) -> StretchRequest<'a> {
        StretchRequest {
            access: &self.access,
            stats_ifd: self.stats_ifd_ref(),
            nodata_f64: self.nodata_f64,
            per_band_nodata: &self.per_band_nodata,
            nodata_override: ctx.nodata_override,
            budget_tracker: ctx.budget_tracker,
            cancel: ctx.cancel,
        }
    }

    fn source_view_with(&self, nodata_override: NodataOverride) -> TiffSourceView<'_> {
        TiffSourceView {
            access: &self.access,
            source_id: self.source_id,
            ifds: &self.ifds,
            nodata_f64: nodata_override.resolve(self.nodata_f64),
            per_band_nodata: &self.per_band_nodata,
            nodata_override,
        }
    }

    fn display_mapping(&self, ctx: &DecodeContext<'_>) -> Result<DisplayMapping, RasterError> {
        let req = self.stretch_request(ctx);
        self.stretch.get_or_compute(&req)
    }

    fn validate_stream_spec(&self, spec: TileStreamSpec) -> Result<(), RasterError> {
        let base = self.base_ifd();
        match (spec.band, spec.format, spec.gutter) {
            (BandKey::Display, PixelFormat::Rgba8UnormSrgb, 0) => Ok(()),
            (BandKey::Index(_), PixelFormat::R32Float, 0 | 1) => {
                resolve_band_index(base, spec.band)?;
                Ok(())
            }
            (BandKey::Index(_), PixelFormat::R8Uint | PixelFormat::R16Uint, 0..=2) => {
                resolve_band_index(base, spec.band)?;
                if spec.is_scientific_u16() {
                    if spec.gutter == 0
                        && base.sample_type == SampleType::U16
                        && base.photometric != Photometric::Palette
                    {
                        Ok(())
                    } else {
                        Err(RasterError::Decode(format!(
                            "scientific R16Uint stream requires gutter=0 and non-palette U16 source samples, got gutter={} {:?} ({:?})",
                            spec.gutter, base.sample_type, base.photometric
                        )))
                    }
                } else {
                    match (spec.format, base.sample_type) {
                        (PixelFormat::R8Uint, SampleType::U8)
                        | (PixelFormat::R16Uint, SampleType::U8 | SampleType::U16) => Ok(()),
                        _ => Err(RasterError::Decode(format!(
                            "categorical format {:?} requires U8/U16 source samples, got {:?}",
                            spec.format, base.sample_type
                        ))),
                    }
                }
            }
            _ => Err(RasterError::Decode(format!(
                "unsupported TIFF stream spec {spec:?}"
            ))),
        }
    }

    fn collect_validated_spans(
        &self,
        ifd: &CachedIfd,
        planes: &[usize],
        chunk_indices: &[u32],
    ) -> Result<Vec<ByteRange>, RasterError> {
        let file_len = self.access.byte_source.len();
        let max_uncompressed_bytes = self.access.max_chunk_bytes;
        let mut ranges = Vec::with_capacity(planes.len() * chunk_indices.len());

        for &idx in chunk_indices {
            let Some(dims) = ifd.chunk_dims(idx) else {
                continue;
            };
            for &plane in planes {
                let Some(span) =
                    ifd.validated_chunk_span(plane, idx, dims, max_uncompressed_bytes, file_len)?
                else {
                    continue;
                };
                ranges.push(ByteRange {
                    offset: span.offset,
                    len: span.byte_count,
                });
            }
        }

        coalesce_byte_ranges(
            &mut ranges,
            DEFAULT_COALESCE_GAP_BYTES,
            DEFAULT_COALESCE_MAX_SPAN_BYTES,
        );
        Ok(ranges)
    }

    fn make_reader<'a>(
        &'a self,
        spec: TileStreamSpec,
        display_mapping: Option<DisplayMapping>,
        nodata_override: NodataOverride,
        mode: ChunkReadMode<'a>,
    ) -> TiffChunkReader<'a> {
        TiffChunkReader::new(
            self.source_view_with(nodata_override),
            spec,
            display_mapping,
            mode,
        )
    }

    fn uint_resample_mode(
        &self,
        spec: TileStreamSpec,
        nodata_override: NodataOverride,
    ) -> UintResampleMode {
        if !spec.is_scientific_u16() {
            return UintResampleMode::Nearest;
        }
        let nodata = match spec.band {
            BandKey::Index(b) => {
                let effective = self
                    .source_view_with(nodata_override)
                    .nodata_for_band(usize::from(b));
                lossless_r16u_nodata(effective).flatten()
            }
            _ => None,
        };
        UintResampleMode::ScientificU16 { nodata }
    }
}

impl RasterSource for TiffSource {
    fn fingerprint(&self) -> SourceFingerprint {
        self.fingerprint
    }

    fn source_id(&self) -> SourceId {
        self.source_id
    }

    fn description(&self) -> &RasterDescription {
        &self.description
    }

    fn is_remote(&self) -> bool {
        self.access.byte_source.is_remote()
    }

    fn needs_display_stretch(&self, nodata: NodataOverride) -> bool {
        needs_display_stretch(self.base_ifd()) && !self.stretch.is_ready(nodata.cache_key())
    }

    fn plan_pointwise_prefetch(
        &self,
        spec: TileStreamSpec,
        level: u8,
        wants: &[(u32, u32)],
        budget: &MemoryBudget,
    ) -> Result<PrefetchPlan, RasterError> {
        self.validate_stream_spec(spec)?;
        let plan = plan_direct(
            &self.grid,
            (self.description.width, self.description.height),
            spec.format,
            spec.gutter,
            level,
            wants,
            budget,
        )?;
        let ifd = find_ifd(&self.ifds, plan.image())?;
        let planes = planes_for_stream(ifd, spec)?;
        let indices = plan.unique_chunk_indices();
        Ok(PrefetchPlan::from_byte_ranges(
            self.collect_validated_spans(ifd, &planes, &indices)?,
        ))
    }

    fn plan_stretch_prefetch(&self, nodata: NodataOverride) -> Result<PrefetchPlan, RasterError> {
        if self.stretch.is_ready(nodata.cache_key()) || !needs_display_stretch(self.base_ifd()) {
            return Ok(PrefetchPlan::None);
        }
        let ifd = self.stats_ifd_ref();
        let picks = pick_sample_chunks(ifd.chunks_per_plane);
        Ok(PrefetchPlan::from_byte_ranges(
            self.collect_validated_spans(ifd, stretch_planes(ifd), &picks)?,
        ))
    }

    fn plan_band_stats_prefetch(
        &self,
        band: BandKey,
        nodata: NodataOverride,
    ) -> Result<PrefetchPlan, RasterError> {
        let BandKey::Index(b) = band else {
            return Ok(PrefetchPlan::None);
        };
        if self.band_stats.is_ready(b, nodata.cache_key()) {
            return Ok(PrefetchPlan::None);
        }
        let ifd = self.stats_ifd_ref();
        let band_idx = usize::from(b);
        if band_idx >= usize::from(ifd.samples_per_pixel) {
            return Ok(PrefetchPlan::None);
        }
        let picks = pick_sample_chunks(ifd.chunks_per_plane);
        let plane = ifd.band_plane(band_idx);
        Ok(PrefetchPlan::from_byte_ranges(
            self.collect_validated_spans(ifd, &[plane], &picks)?,
        ))
    }

    fn default_stream_spec(&self) -> TileStreamSpec {
        let base = self.base_ifd();
        if base.photometric == Photometric::Palette {
            let fmt = base
                .sample_type
                .categorical_pixel_format()
                .unwrap_or(PixelFormat::R8Uint);
            return stream_spec_for_band(BandKey::Index(0), fmt);
        }
        // Single-band numeric >8-bit or float rasters default to the Scientific
        // track: lossless `R16Uint` for eligible `U16` optical rasters, else
        // `R32Float` for lossless live stretch, colormaps, and histograms.
        if base.data_bands == 1
            && base.alpha_channel().is_none()
            && !matches!(base.sample_type, SampleType::U8)
        {
            return preferred_scientific_stream_spec(
                &self.description,
                BandKey::Index(0),
                NodataOverride::Source,
            );
        }
        DISPLAY_STREAM_SPEC
    }

    fn pyramid_meta(&self, spec: TileStreamSpec) -> Result<PyramidMeta, RasterError> {
        self.validate_stream_spec(spec)?;
        if spec.format == PixelFormat::Rgba8UnormSrgb && spec.gutter == 0 {
            return Ok(PyramidMeta {
                source: self.source_id,
                spec,
                levels: self.description.levels.clone(),
            });
        }
        let (resolved_spec, levels) = resolve_chunked_pyramid_plan(
            &self.grid,
            self.description.width,
            self.description.height,
            spec,
            &self.budget_snapshot,
            !self.is_remote(),
        );
        Ok(PyramidMeta {
            source: self.source_id,
            spec: resolved_spec,
            levels,
        })
    }

    fn pass_peak_bytes(&self, spec: TileStreamSpec) -> u64 {
        self.grid.pass_peak_bytes(
            (self.description.width, self.description.height),
            spec.format,
            spec.gutter,
        )
    }

    fn decode_pointwise_tile(
        &self,
        spec: TileStreamSpec,
        level: u8,
        tx: u32,
        ty: u32,
        ctx: &DecodeContext<'_>,
    ) -> Result<DecodedTile, RasterError> {
        self.validate_stream_spec(spec)?;
        let mapping = if spec.format == PixelFormat::Rgba8UnormSrgb {
            Some(self.display_mapping(ctx)?)
        } else {
            None
        };
        let mut reader = self.make_reader(
            spec,
            mapping,
            ctx.nodata_override,
            ChunkReadMode::Pointwise {
                chunk_cache: ctx.chunk_cache,
                budget_tracker: ctx.budget_tracker,
            },
        );
        let wants = [(tx, ty)];
        let uint_mode = self.uint_resample_mode(spec, ctx.nodata_override);
        let req = DirectRead {
            grid: &self.grid,
            base: (self.description.width, self.description.height),
            format: spec.format,
            uint_mode,
            gutter: spec.gutter,
            level,
            wants: &wants,
            budget: ctx.budget,
            budget_tracker: ctx.budget_tracker,
            cancel: ctx.cancel,
        };
        let mut produced: Option<DecodedTile> = None;
        direct(&mut reader, &req, &mut |emitted| {
            let tile = DecodedTile::try_with_valid_region(
                emitted.width,
                emitted.height,
                emitted.valid_w,
                emitted.valid_h,
                emitted.gutter,
                spec.format,
                emitted.bytes,
            )
            .map_err(|e| RasterError::Decode(e.to_string()))?;
            produced = Some(tile);
            Ok(())
        })?;
        produced.ok_or_else(|| {
            let scheme = self
                .pyramid_meta(spec)
                .map(|m| m.scheme())
                .unwrap_or_else(|_| {
                    let max_level = self.description.levels.len().saturating_sub(1) as u8;
                    veldmap_core::tile::TileScheme::RasterPyramid { max_level }
                });
            RasterError::TileOutOfRange {
                scheme,
                level,
                x: tx,
                y: ty,
            }
        })
    }

    fn produce_pass(
        &self,
        spec: TileStreamSpec,
        ctx: &DecodeContext<'_>,
        emit: TileEmit<'_>,
    ) -> Result<(), RasterError> {
        if self.is_remote() {
            return Err(RasterError::RemotePassUnsupported(
                "whole-file sequential pass is forbidden on remote HTTP sources".to_owned(),
            ));
        }
        self.validate_stream_spec(spec)?;
        let mapping = if spec.format == PixelFormat::Rgba8UnormSrgb {
            Some(self.display_mapping(ctx)?)
        } else {
            None
        };
        let pass_peak_bytes = self.grid.admit_pass_peak(
            (self.description.width, self.description.height),
            spec.format,
            spec.gutter,
            ctx.budget.decode_working_bytes,
        )?;
        let _pass_lease = ctx
            .budget_tracker
            .reserve_blocking(pass_peak_bytes, ctx.cancel)?;

        let mut reader = self.make_reader(
            spec,
            mapping,
            ctx.nodata_override,
            ChunkReadMode::SequentialPass,
        );
        let uint_mode = self.uint_resample_mode(spec, ctx.nodata_override);
        pass(
            &mut reader,
            &self.grid,
            (self.description.width, self.description.height),
            spec.format,
            uint_mode,
            spec.gutter,
            ctx.cancel,
            emit,
        )
    }

    fn sample_band(
        &self,
        spec: TileStreamSpec,
        px: u32,
        py: u32,
        ctx: &DecodeContext<'_>,
    ) -> Result<BandSample, RasterError> {
        self.sample_band_impl(spec, px, py, false, true, ctx)
    }

    fn sample_band_base_cached(
        &self,
        spec: TileStreamSpec,
        px: u32,
        py: u32,
        ctx: &DecodeContext<'_>,
    ) -> Result<BandSample, RasterError> {
        self.sample_band_impl(spec, px, py, false, false, ctx)
    }

    fn sample_band_exact(
        &self,
        spec: TileStreamSpec,
        px: u32,
        py: u32,
        ctx: &DecodeContext<'_>,
    ) -> Result<BandSample, RasterError> {
        self.sample_band_impl(spec, px, py, true, false, ctx)
    }

    fn band_stats(
        &self,
        band: BandKey,
        ctx: &DecodeContext<'_>,
    ) -> Result<Option<BandStats>, RasterError> {
        let BandKey::Index(b) = band else {
            return Ok(None);
        };
        let (scale, offset) = self.band_scale_offset(band);
        let band_nodata = self
            .source_view_with(ctx.nodata_override)
            .nodata_for_band(usize::from(b));
        let req = self.stretch_request(ctx);
        self.band_stats
            .get_or_compute(b, scale, offset, band_nodata, &req)
    }

    fn color_map(&self) -> Option<Arc<[[u8; 4]]>> {
        self.base_ifd().color_map.clone()
    }

    fn plan_region_chunks(
        &self,
        spec: TileStreamSpec,
        rect: PixelRect,
    ) -> Result<Vec<RegionChunkPlan>, RasterError> {
        self.validate_stream_spec(spec)?;
        plan_tiff_region_chunks(
            self.source_view_with(NodataOverride::Source),
            spec.band,
            spec.format,
            rect,
        )
    }

    fn read_region_chunk(
        &self,
        spec: TileStreamSpec,
        chunk_index: u32,
        cache_policy: ChunkCachePolicy,
        ctx: &DecodeContext<'_>,
    ) -> Result<RegionChunk, RasterError> {
        self.validate_stream_spec(spec)?;
        let band_idx = resolve_band_index(self.base_ifd(), spec.band)?;
        read_tiff_region_chunk(
            self.source_view_with(ctx.nodata_override),
            spec,
            band_idx,
            self.band_scale_offset(spec.band),
            chunk_index,
            cache_policy,
            ctx,
        )
    }
}

#[cfg(test)]
#[path = "tiff_tests.rs"]
mod tests;
