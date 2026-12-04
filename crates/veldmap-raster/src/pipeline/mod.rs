//! Format-agnostic analytical raster pyramid pipeline: band metadata, static
//! pyramid plans, chunk grid & execution driver, singleflight chunk cache,
//! cascade emission, resampling, radiometry, and `TileScheduler`.

use veldmap_core::budget::{DecodeBudgetTracker, MemoryBudget};
use veldmap_core::sync::CancelToken;
use veldmap_core::tile::NodataOverride;

mod binding;
mod cascade;
mod chunk_cache;
mod driver;
mod grid;
mod metadata;
mod peak;
mod plan;
mod radiometry;
mod region;
mod resample;
mod scheduler;
mod singleflight;
mod source;

#[cfg(any(test, feature = "test-support"))]
pub use binding::frame_from_description;
pub use binding::frame_from_description_with_override;
pub use cascade::{EmittedTile, TileEmit};
pub use chunk_cache::SharedChunkCache;
pub use metadata::{
    BandInfo, BandSample, BandStats, ExternalBandMeta, GeoPlacement, GeoTie, HISTOGRAM_BINS,
    PlacementCrs, RasterDescription, SampleType, lossless_r16u_nodata, scientific_r16u_nodata,
};
#[cfg(any(test, feature = "test-support"))]
pub use plan::MAX_SOURCE_SIDE;
pub use plan::{
    DISPLAY_STREAM_SPEC, LevelPlan, PyramidMeta, QA_MASK_GUTTER_PX, ServeMode,
    preferred_scientific_stream_spec, qa_stream_spec_for_band, relief_stream_spec_for_band,
    scientific_r16u_stream_spec_for_band, stream_spec_for_band,
};
pub use region::{
    ChunkCachePolicy, PixelRect, RegionChunk, RegionChunkPlan, RegionChunkValues,
    aligned_block_footprint_bytes, batch_region_chunk_plans, collect_batch_prefetch_plan,
    prefetch_plan_footprint_bytes,
};
pub use scheduler::{AdmittedPass, AdmittedTile, TileFailureOutcome, TileScheduler};
pub use source::{
    ByteRange, DEFAULT_COALESCE_GAP_BYTES, DEFAULT_COALESCE_MAX_SPAN_BYTES, PrefetchPlan,
    RasterSource, coalesce_byte_ranges,
};

pub(crate) use cascade::{Cascade, bleed_display_emit, bytes as cascade_bytes};
pub(crate) use chunk_cache::{ChunkKey, DecodedChunk};
pub(crate) use driver::{Chunked, DirectRead, alloc_empty_surface, direct, pass, plan_direct};
pub(crate) use grid::{Grid, Overview, admit_chunk_working_bytes, chunk_working_bytes};
pub(crate) use metadata::is_valid_lat_lon;
pub(crate) use plan::{
    build_chunked_level_table, check_max_source_side, resolve_chunked_pyramid_plan,
};
pub(crate) use radiometry::{
    DisplayMapping, PixelLayout, STRETCH_SAMPLES, apply_rgba8_collar_nodata, compute_band_stats,
    expand_u8_into_rgba, is_data_f64, normalize_alpha_u8, percentile_stretch, raw_bytes_to_rgba,
    read_native_sample_f64,
};
pub(crate) use resample::{UintResampleMode, Window, resample_rgba8_window};
pub(crate) use singleflight::SingleflightMap;

/// Shared runtime context passed into analytical raster decoding calls.
pub struct DecodeContext<'a> {
    pub chunk_cache: &'a SharedChunkCache,
    pub budget_tracker: &'a DecodeBudgetTracker,
    pub budget: &'a MemoryBudget,
    pub cancel: &'a CancelToken,
    /// User-configured NoData / black-collar override applied at decode time.
    pub nodata_override: NodataOverride,
}

impl<'a> DecodeContext<'a> {
    /// Construct a decode context using the source's embedded NoData metadata.
    pub fn new(
        chunk_cache: &'a SharedChunkCache,
        budget_tracker: &'a DecodeBudgetTracker,
        budget: &'a MemoryBudget,
        cancel: &'a CancelToken,
    ) -> Self {
        Self {
            chunk_cache,
            budget_tracker,
            budget,
            cancel,
            nodata_override: NodataOverride::Source,
        }
    }

    /// Return a copy of this context with `nodata_override` applied.
    pub fn with_nodata_override(mut self, nodata_override: NodataOverride) -> Self {
        self.nodata_override = nodata_override.sanitized();
        self
    }
}
