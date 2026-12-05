//! Thin format-agnostic analytical [`RasterSource`] seam over concrete
//! decoders ([`crate::tiff::TiffSource`], [`crate::adapters::PngSource`], and
//! [`crate::adapters::JpegSource`]).

use veldmap_core::budget::MemoryBudget;
use veldmap_core::tile::{
    BandKey, DecodedTile, NodataOverride, SourceFingerprint, SourceId, TileStreamSpec,
};

use crate::RasterError;

use super::DecodeContext;
use super::cascade::TileEmit;
use super::metadata::{BandSample, BandStats, RasterDescription};
use super::plan::{DISPLAY_STREAM_SPEC, PyramidMeta};
use super::region::{ChunkCachePolicy, PixelRect, RegionChunk, RegionChunkPlan};

/// Default maximum gap (`64 KiB`) bridged when coalescing remote byte ranges.
pub const DEFAULT_COALESCE_GAP_BYTES: u64 = 64 * 1024;

/// Default maximum merged span length (`4 MiB`) when coalescing remote byte ranges.
pub const DEFAULT_COALESCE_MAX_SPAN_BYTES: u64 = 4 * 1024 * 1024;

/// Contiguous byte span `(offset, len)` inside a raster's backing
/// [`veldmap_core::io::ByteSource`], used by remote COG batch prefetchers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ByteRange {
    pub offset: u64,
    pub len: u64,
}

/// Transport-agnostic prefetch plan returned by [`RasterSource`] planners and
/// stored on [`RegionChunkPlan`].
///
/// Decouples scheduling, analytics, export, and Click-to-Inspect from concrete
/// HTTP byte-range transport details behind a unified `RemotePrefetcher` seam.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum PrefetchPlan {
    /// No remote prefetch needed (local source, warm cache, or empty region).
    #[default]
    None,
    /// Contiguous byte spans inside a single [`veldmap_core::io::ByteSource`].
    ByteRanges(Vec<ByteRange>),
}

impl PrefetchPlan {
    /// Wrap non-empty `ranges` into [`Self::ByteRanges`], or [`Self::None`]
    /// when empty.
    pub fn from_byte_ranges(mut ranges: Vec<ByteRange>) -> Self {
        ranges.retain(|r| r.len > 0);
        if ranges.is_empty() {
            Self::None
        } else {
            Self::ByteRanges(ranges)
        }
    }

    /// Return `true` when this plan carries no byte ranges.
    pub fn is_empty(&self) -> bool {
        match self {
            Self::None => true,
            Self::ByteRanges(ranges) => ranges.is_empty(),
        }
    }

    /// Borrow planned byte ranges (`&[]` when [`Self::None`]).
    pub fn byte_ranges(&self) -> &[ByteRange] {
        match self {
            Self::ByteRanges(ranges) => ranges.as_slice(),
            Self::None => &[],
        }
    }

    /// Merge another [`PrefetchPlan`] into `self`.
    pub fn extend(&mut self, other: Self) {
        match (&mut *self, other) {
            (_, Self::None) => {}
            (Self::None, other) => *self = other,
            (Self::ByteRanges(dst), Self::ByteRanges(src)) => dst.extend(src),
        }
    }

    /// Coalesce byte ranges (bridging gaps `<= max_gap` up to `max_merged_len`),
    /// normalizing empty results to [`Self::None`].
    pub fn coalesce(&mut self, max_gap: u64, max_merged_len: u64) {
        match self {
            Self::None => {}
            Self::ByteRanges(ranges) => {
                coalesce_byte_ranges(ranges, max_gap, max_merged_len);
                if ranges.is_empty() {
                    *self = Self::None;
                }
            }
        }
    }
}

/// Sort `ranges` by `offset` and coalesce overlapping or nearby spans whose
/// gap is `<= max_gap` and merged span length stays `<= max_merged_len`.
pub fn coalesce_byte_ranges(ranges: &mut Vec<ByteRange>, max_gap: u64, max_merged_len: u64) {
    ranges.retain(|r| r.len > 0);
    if ranges.len() <= 1 {
        return;
    }
    ranges.sort_unstable_by_key(|r| (r.offset, r.len));
    let mut write = 0usize;
    for read in 1..ranges.len() {
        let cur = ranges[write];
        let next = ranges[read];
        let cur_end = cur.offset.saturating_add(cur.len);
        let next_end = next.offset.saturating_add(next.len);
        let merged_end = cur_end.max(next_end);
        let merged_len = merged_end.saturating_sub(cur.offset);
        if (next.offset <= cur_end.saturating_add(max_gap) && merged_len <= max_merged_len)
            || next_end <= cur_end
        {
            ranges[write].len = merged_len;
        } else {
            write += 1;
            ranges[write] = next;
        }
    }
    ranges.truncate(write + 1);
}

/// Format-agnostic opened analytical raster source capable of describing its
/// pyramid, producing pointwise or sequential-pass tiles across `Display`,
/// `Scientific`, and `Categorical` tracks, and answering zoom-invariant
/// native-resolution pixel queries.
pub trait RasterSource: Send + Sync {
    /// Content fingerprint identifying this source for disk-cache keying.
    fn fingerprint(&self) -> SourceFingerprint;

    /// Deterministic [`SourceId`] derived from [`Self::fingerprint`].
    fn source_id(&self) -> SourceId;

    /// Parsed header metadata, georeference binding info, and pyramid plan.
    fn description(&self) -> &RasterDescription;

    /// Return `true` when this source reads over a high-latency remote
    /// transport (e.g., HTTP Range COGs).
    fn is_remote(&self) -> bool {
        false
    }

    /// Return `true` when `Display` (`Rgba8UnormSrgb`) rendering still requires
    /// computing an initial percentile stretch for `nodata` before tile decode.
    fn needs_display_stretch(&self, nodata: NodataOverride) -> bool {
        let _ = nodata;
        false
    }

    /// Plan coalesced remote prefetch inputs required for pointwise decoding of
    /// `wants` at `level` for stream `spec`.
    fn plan_pointwise_prefetch(
        &self,
        spec: TileStreamSpec,
        level: u8,
        wants: &[(u32, u32)],
        budget: &MemoryBudget,
    ) -> Result<PrefetchPlan, RasterError> {
        let _ = (spec, level, wants, budget);
        Ok(PrefetchPlan::None)
    }

    /// Plan coalesced remote prefetch inputs needed to compute the initial
    /// display percentile stretch for `nodata` ([`PrefetchPlan::None`] when
    /// already computed or 8-bit identity).
    fn plan_stretch_prefetch(&self, nodata: NodataOverride) -> Result<PrefetchPlan, RasterError> {
        let _ = nodata;
        Ok(PrefetchPlan::None)
    }

    /// Plan coalesced remote prefetch inputs needed to compute sampled
    /// statistics for `(band, nodata)` ([`PrefetchPlan::None`] when already
    /// cached or unsupported).
    fn plan_band_stats_prefetch(
        &self,
        band: BandKey,
        nodata: NodataOverride,
    ) -> Result<PrefetchPlan, RasterError> {
        let _ = (band, nodata);
        Ok(PrefetchPlan::None)
    }

    /// Default [`TileStreamSpec`] recommended when first opening this raster.
    fn default_stream_spec(&self) -> TileStreamSpec {
        DISPLAY_STREAM_SPEC
    }

    /// Scheduler-facing [`PyramidMeta`] for stream `spec`.
    ///
    /// Implementations may downgrade `meta.spec.gutter` from `1` to `0`
    /// stream-wide when oversized chunks would degrade admissibility or
    /// pointwise eligibility; callers must use the returned `meta.spec`.
    fn pyramid_meta(&self, spec: TileStreamSpec) -> Result<PyramidMeta, RasterError> {
        if spec.same_stream(DISPLAY_STREAM_SPEC) {
            Ok(PyramidMeta {
                source: self.source_id(),
                spec,
                levels: self.description().levels.clone(),
            })
        } else {
            Err(RasterError::Decode(format!(
                "raster source only supports Display RGBA8 stream, not {spec:?}"
            )))
        }
    }

    /// Estimated peak working bytes required by [`Self::produce_pass`] for `spec`.
    fn pass_peak_bytes(&self, spec: TileStreamSpec) -> u64;

    /// Run a sequential top-to-bottom pass for stream `spec`, emitting every
    /// pyramid tile via `emit`.
    fn produce_pass(
        &self,
        spec: TileStreamSpec,
        ctx: &DecodeContext<'_>,
        emit: TileEmit<'_>,
    ) -> Result<(), RasterError>;

    /// Produce a single pointwise tile `(level, tx, ty)` for stream `spec` into
    /// a validated [`DecodedTile`].
    fn decode_pointwise_tile(
        &self,
        spec: TileStreamSpec,
        level: u8,
        tx: u32,
        ty: u32,
        ctx: &DecodeContext<'_>,
    ) -> Result<DecodedTile, RasterError> {
        let _ = (spec, tx, ty, ctx);
        Err(RasterError::Decode(format!(
            "raster source does not support pointwise random access at level {level}; use sequential pass"
        )))
    }

    /// Zoom-invariant CPU sample readout for active stream `spec` at base
    /// pixel `(px, py)` (strictly cache-only on remote sources for zero-HTTP
    /// interactive hover, falling back to the finest cached overview IFD in
    /// `SharedChunkCache` when base IFD 0 is uncached).
    fn sample_band(
        &self,
        spec: TileStreamSpec,
        px: u32,
        py: u32,
        ctx: &DecodeContext<'_>,
    ) -> Result<BandSample, RasterError>;

    /// Cache-only native **base-IFD** (`image == 0`) single-pixel probe without
    /// falling back to reduced-resolution overview IFDs.
    ///
    /// Used by Click-to-Inspect as a zero-HTTP fast path before issuing a
    /// native-resolution remote fetch, ensuring clicks never return coarse
    /// overview pixels when base IFD 0 is uncached.
    fn sample_band_base_cached(
        &self,
        spec: TileStreamSpec,
        px: u32,
        py: u32,
        ctx: &DecodeContext<'_>,
    ) -> Result<BandSample, RasterError> {
        self.sample_band(spec, px, py, ctx)
    }

    /// Exact native-precision single-pixel readout for explicit user queries
    /// (such as Click-to-Inspect) where the caller has already prefetched or
    /// permitted blocking remote I/O on a dedicated non-Tokio pool.
    ///
    /// Returns exact `{ raw, physical }` directly from the base IFD (including
    /// native `f64` for `U32`/`I32`/`F64` remote COGs) without back-computing
    /// `raw` from scaled physical values.
    fn sample_band_exact(
        &self,
        spec: TileStreamSpec,
        px: u32,
        py: u32,
        ctx: &DecodeContext<'_>,
    ) -> Result<BandSample, RasterError> {
        self.sample_band(spec, px, py, ctx)
    }

    /// Compute or return cached sampled physical statistics and histograms for
    /// `band` (`None` if unsupported or all nodata).
    fn band_stats(
        &self,
        band: BandKey,
        ctx: &DecodeContext<'_>,
    ) -> Result<Option<BandStats>, RasterError> {
        let _ = (band, ctx);
        Ok(None)
    }

    /// Optional embedded palette RGBA LUT (e.g., TIFF `ColorMap` tag 320).
    fn color_map(&self) -> Option<std::sync::Arc<[[u8; 4]]>> {
        None
    }

    /// Plan all base-IFD chunks intersecting `rect` for `spec`, along with
    /// validated byte ranges for remote COG batch prefetching.
    fn plan_region_chunks(
        &self,
        spec: TileStreamSpec,
        rect: PixelRect,
    ) -> Result<Vec<RegionChunkPlan>, RasterError> {
        let _ = (spec, rect);
        Err(RasterError::Decode(
            "chunked region reading is not supported by this raster format".to_owned(),
        ))
    }

    /// Decode a single base-IFD chunk `chunk_index` for `spec` into physical
    /// `f64` scalar values or raw `u16` categorical classes, obeying
    /// `cache_policy`, `ctx.nodata_override`, and `ctx.budget_tracker` /
    /// `ctx.cancel`.
    fn read_region_chunk(
        &self,
        spec: TileStreamSpec,
        chunk_index: u32,
        cache_policy: ChunkCachePolicy,
        ctx: &DecodeContext<'_>,
    ) -> Result<RegionChunk, RasterError> {
        let _ = (spec, chunk_index, cache_policy, ctx);
        Err(RasterError::Decode(
            "chunked region reading is not supported by this raster format".to_owned(),
        ))
    }
}
