//! Integration tests for `RasterSource` chunk/tile region planning, decoding,
//! native `f64` precision on `U32` rasters, `SharedChunkCache` policies,
//! stripped TIFF budget/cancellation, and `SCL` `GDAL_NODATA = 0` handling.

use std::sync::Arc;

use veldmap_core::budget::{DecodeBudgetTracker, MemoryBudget};
use veldmap_core::io::testing::MemoryByteSource;
use veldmap_core::sync::CancelToken;
use veldmap_core::tile::{BandKey, PixelFormat, SourceFingerprint};
use veldmap_raster::test_support::{
    write_stripped_u32_geotiff, write_tiled_f32_geotiff, write_tiled_scl_u8_geotiff,
};
use veldmap_raster::{
    ChunkCachePolicy, DecodeContext, PixelRect, RasterSource, RegionChunkValues, SharedChunkCache,
    TiffSource, batch_region_chunk_plans,
};

fn open_mem_tiff(bytes: Vec<u8>) -> TiffSource {
    let mut digest = [0u8; 32];
    let len_bytes = (bytes.len() as u64).to_le_bytes();
    digest[..8].copy_from_slice(&len_bytes);
    for (i, b) in bytes.iter().take(24).enumerate() {
        digest[8 + i] = *b;
    }
    let fp = SourceFingerprint::from_digest(digest);
    let src: Arc<dyn veldmap_core::io::ByteSource> = Arc::new(MemoryByteSource::new(bytes.into()));
    let cancel = CancelToken::new();
    TiffSource::open(src, fp, &MemoryBudget::default(), &cancel).expect("open synthetic TIFF")
}

#[test]
fn tiled_f32_region_reader_applies_scale_offset_nodata_and_cache_policy() {
    let dir = std::env::temp_dir().join("veldmap_test_region_f32");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("tiled_f32.tif");
    write_tiled_f32_geotiff(
        &path,
        40,
        40,
        16,
        10.0,
        Some(-9999.0),
        Some((0.01, 1.0, "reflectance")),
        |x, y| {
            if x == 5 && y == 5 {
                -9999.0
            } else {
                (x + y) as f32
            }
        },
    )
    .expect("write tiled f32");
    let tiff = open_mem_tiff(std::fs::read(&path).expect("read bytes"));
    let _ = std::fs::remove_dir_all(&dir);

    let budget = MemoryBudget::default();
    let cache = SharedChunkCache::new(budget.decoded_chunk_cache_bytes);
    let tracker = DecodeBudgetTracker::new(budget.decode_working_bytes);
    let cancel = CancelToken::new();
    let ctx = DecodeContext {
        chunk_cache: &cache,
        budget_tracker: &tracker,
        budget: &budget,
        cancel: &cancel,
    };

    let plans = tiff
        .plan_region_chunks(
            BandKey::Index(0),
            PixelFormat::R32Float,
            PixelRect::new(0, 0, 20, 20),
        )
        .expect("plan chunks");
    // 20x20 over 16x16 tiles spans 2x2 = 4 tiles.
    assert_eq!(plans.len(), 4);

    // ReadOnly decodes without inserting into SharedChunkCache.
    let chunk0 = tiff
        .read_region_chunk(
            BandKey::Index(0),
            PixelFormat::R32Float,
            plans[0].chunk_index,
            ChunkCachePolicy::ReadOnly,
            &ctx,
        )
        .expect("read chunk 0");
    assert_eq!(
        chunk0.sample_f64(5, 5),
        None,
        "declared nodata must map to None"
    );
    let expected = 10.0_f64.mul_add(0.01, 1.0);
    assert!((chunk0.sample_f64(3, 7).expect("valid pixel") - expected).abs() < 1e-6);

    // ReadWrite populates SharedChunkCache and yields identical physical values.
    let chunk0_rw = tiff
        .read_region_chunk(
            BandKey::Index(0),
            PixelFormat::R32Float,
            plans[0].chunk_index,
            ChunkCachePolicy::ReadWrite,
            &ctx,
        )
        .expect("read chunk 0 rw");
    assert!((chunk0_rw.sample_f64(3, 7).expect("valid rw") - expected).abs() < 1e-6);
}

#[test]
fn stripped_u32_region_reader_preserves_f64_precision_and_honors_cancel() {
    let dir = std::env::temp_dir().join("veldmap_test_region_u32");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("stripped_u32.tif");
    // Value > 2^24 (16_777_217) cannot be represented exactly in f32!
    let exact_big: u32 = 16_777_217;
    write_stripped_u32_geotiff(&path, 16, 16, 4, |x, y| exact_big + x + y * 16)
        .expect("write stripped u32");
    let tiff = open_mem_tiff(std::fs::read(&path).expect("read bytes"));
    let _ = std::fs::remove_dir_all(&dir);

    let budget = MemoryBudget::default();
    let cache = SharedChunkCache::new(budget.decoded_chunk_cache_bytes);
    let tracker = DecodeBudgetTracker::new(budget.decode_working_bytes);
    let cancel = CancelToken::new();
    let ctx = DecodeContext {
        chunk_cache: &cache,
        budget_tracker: &tracker,
        budget: &budget,
        cancel: &cancel,
    };

    let plans = tiff
        .plan_region_chunks(
            BandKey::Index(0),
            PixelFormat::R32Float,
            PixelRect::new(0, 0, 16, 16),
        )
        .expect("plan strips");
    assert_eq!(plans.len(), 4);

    let chunk = tiff
        .read_region_chunk(
            BandKey::Index(0),
            PixelFormat::R32Float,
            plans[0].chunk_index,
            ChunkCachePolicy::ReadWrite,
            &ctx,
        )
        .expect("read strip 0");
    assert_eq!(
        chunk.sample_f64(0, 0),
        Some(f64::from(exact_big)),
        "U32 region read must bypass f32 cache to preserve >24-bit precision"
    );
    assert_eq!(
        chunk.sample_f64(1, 0),
        Some(f64::from(exact_big + 1)),
        "adjacent >2^24 integer must remain distinct in f64"
    );

    // Pre-cancelled token aborts immediately.
    cancel.cancel();
    let err = tiff
        .read_region_chunk(
            BandKey::Index(0),
            PixelFormat::R32Float,
            plans[1].chunk_index,
            ChunkCachePolicy::ReadOnly,
            &ctx,
        )
        .expect_err("cancelled read must fail");
    assert!(err.is_cancelled());
}

#[test]
fn scl_region_reader_preserves_class_zero_and_batches_chunks() {
    let dir = std::env::temp_dir().join("veldmap_test_region_scl");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("scl.tif");
    write_tiled_scl_u8_geotiff(&path, 32, 32, 16, 20.0, |x, _y| match x % 3 {
        0 => 0, // ESA No Data (also GDAL_NODATA = 0)
        1 => 4, // Vegetation
        _ => 9, // Cloud High Probability
    })
    .expect("write scl");
    let tiff = open_mem_tiff(std::fs::read(&path).expect("read bytes"));
    let _ = std::fs::remove_dir_all(&dir);

    let budget = MemoryBudget::default();
    let cache = SharedChunkCache::new(budget.decoded_chunk_cache_bytes);
    let tracker = DecodeBudgetTracker::new(budget.decode_working_bytes);
    let cancel = CancelToken::new();
    let ctx = DecodeContext {
        chunk_cache: &cache,
        budget_tracker: &tracker,
        budget: &budget,
        cancel: &cancel,
    };

    let plans = tiff
        .plan_region_chunks(
            BandKey::Index(0),
            PixelFormat::R8Uint,
            PixelRect::new(0, 0, 32, 32),
        )
        .expect("plan scl");
    assert_eq!(plans.len(), 4);
    let batches = batch_region_chunk_plans(&plans, 64 * 1024, 64 * 1024);
    assert!(!batches.is_empty());

    let chunk = tiff
        .read_region_chunk(
            BandKey::Index(0),
            PixelFormat::R8Uint,
            plans[0].chunk_index,
            ChunkCachePolicy::ReadOnly,
            &ctx,
        )
        .expect("read scl chunk");
    assert!(matches!(
        chunk.values,
        RegionChunkValues::CategoricalU16 {
            nodata: Some(0),
            is_sparse: false,
            ..
        }
    ));
    assert_eq!(chunk.sample_u16_raw(0, 0), Some(0));
    assert_eq!(chunk.sample_u16_raw(1, 0), Some(4));
    assert_eq!(chunk.sample_u16_raw(2, 0), Some(9));
}
