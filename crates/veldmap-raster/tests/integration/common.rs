//! Shared synthetic TIFF/COG fixture builders for `veldmap-raster` integration tests.

use std::sync::Arc;

use veldmap_core::budget::{DecodeBudgetTracker, MemoryBudget};
use veldmap_core::io::testing::MemoryByteSource;
use veldmap_core::sync::CancelToken;
use veldmap_core::tile::{BandKey, PixelFormat};
use veldmap_raster::{
    BandSample, DecodeContext, RasterError, RasterSource, SharedChunkCache, TiffSource,
};

pub use veldmap_raster::test_support::{
    TiffIfdHeader, build_multi_tile_tiff, build_raw_tiff, build_rgb_4x4_tiff, build_stripped_tiff,
    build_tiled_cog, fake_fingerprint, rgb_pattern, tag_f64_vec, tag_rational_vec, tag_u16,
    tag_u16_vec, tag_u32, write_ifd_header, write_single_strip_u32, write_single_strip_u64,
};

/// Reusable budget + chunk-cache + cancel test harness for integration tests.
pub struct DecodeHarness {
    pub budget: MemoryBudget,
    pub cancel: CancelToken,
    pub chunk_cache: SharedChunkCache,
    pub tracker: DecodeBudgetTracker,
}

impl Default for DecodeHarness {
    fn default() -> Self {
        Self::new()
    }
}

impl DecodeHarness {
    pub fn new() -> Self {
        let budget = MemoryBudget::default();
        let chunk_cache = SharedChunkCache::new(budget.decoded_chunk_cache_bytes);
        let tracker = DecodeBudgetTracker::new(budget.decode_working_bytes);
        Self {
            budget,
            cancel: CancelToken::new(),
            chunk_cache,
            tracker,
        }
    }

    pub fn ctx(&self) -> DecodeContext<'_> {
        DecodeContext {
            chunk_cache: &self.chunk_cache,
            budget_tracker: &self.tracker,
            budget: &self.budget,
            cancel: &self.cancel,
            nodata_override: veldmap_core::tile::NodataOverride::Source,
        }
    }
}

/// Open an in-memory TIFF byte vector with a deterministic fingerprint.
pub fn open_mem_tiff(
    bytes: Vec<u8>,
    budget: &MemoryBudget,
    cancel: &CancelToken,
) -> Result<TiffSource, RasterError> {
    let fp = fake_fingerprint(&bytes);
    TiffSource::open(
        Arc::new(MemoryByteSource::from_vec(bytes)),
        fp,
        budget,
        cancel,
    )
}

/// Test helper wrapping [`RasterSource::sample_band`] for display RGBA8 readouts.
pub fn sample_display_rgba(
    src: &dyn RasterSource,
    px: u32,
    py: u32,
    ctx: &DecodeContext<'_>,
) -> Result<Option<[u8; 4]>, RasterError> {
    match src.sample_band(
        veldmap_raster::stream_spec_for_band(BandKey::Display, PixelFormat::Rgba8UnormSrgb),
        px,
        py,
        ctx,
    )? {
        BandSample::Rgba(px) => Ok(Some(px)),
        BandSample::Nodata | BandSample::Unavailable => Ok(None),
        other => panic!("unexpected sample for display stream: {other:?}"),
    }
}
