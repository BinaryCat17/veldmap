//! Integration tests for `RasterSource` chunk/tile region planning, decoding,
//! native `f64` precision on `U32` rasters, `SharedChunkCache` policies,
//! stripped TIFF budget/cancellation, and `SCL` `GDAL_NODATA = 0` handling.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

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

struct TempTestDir(PathBuf);

impl TempTestDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "veldmap_test_region_{tag}_{}_{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempTestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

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
    let dir = TempTestDir::new("f32");
    let path = dir.path().join("tiled_f32.tif");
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

    let budget = MemoryBudget::default();
    let cache = SharedChunkCache::new(budget.decoded_chunk_cache_bytes);
    let tracker = DecodeBudgetTracker::new(budget.decode_working_bytes);
    let cancel = CancelToken::new();
    let ctx = DecodeContext {
        chunk_cache: &cache,
        budget_tracker: &tracker,
        budget: &budget,
        cancel: &cancel,
        nodata_override: veldmap_core::tile::NodataOverride::Source,
    };

    let plans = tiff
        .plan_region_chunks(
            veldmap_raster::stream_spec_for_band(BandKey::Index(0), PixelFormat::R32Float),
            PixelRect::new(0, 0, 40, 40),
        )
        .expect("plan chunks");
    // 40x40 over 16x16 tiles spans 3x3 = 9 tiles (including clipped 8x8 corner tile).
    assert_eq!(plans.len(), 9);
    assert_eq!(plans[8].rect, PixelRect::new(32, 32, 8, 8));

    // ReadOnly decodes without inserting into SharedChunkCache.
    let chunk0 = tiff
        .read_region_chunk(
            veldmap_raster::stream_spec_for_band(BandKey::Index(0), PixelFormat::R32Float),
            plans[0].chunk_index,
            ChunkCachePolicy::ReadOnly,
            &ctx,
        )
        .expect("read chunk 0");
    assert_eq!(
        cache.stats(),
        (0, 0, 0),
        "ReadOnly miss must not insert into SharedChunkCache"
    );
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
            veldmap_raster::stream_spec_for_band(BandKey::Index(0), PixelFormat::R32Float),
            plans[0].chunk_index,
            ChunkCachePolicy::ReadWrite,
            &ctx,
        )
        .expect("read chunk 0 rw");
    assert_eq!(
        cache.stats(),
        (0, 1, 0),
        "ReadWrite must populate SharedChunkCache on miss"
    );
    assert!((chunk0_rw.sample_f64(3, 7).expect("valid rw") - expected).abs() < 1e-6);

    // Subsequent ReadOnly reuses the warm cache hit without re-decoding.
    let chunk0_hit = tiff
        .read_region_chunk(
            veldmap_raster::stream_spec_for_band(BandKey::Index(0), PixelFormat::R32Float),
            plans[0].chunk_index,
            ChunkCachePolicy::ReadOnly,
            &ctx,
        )
        .expect("read chunk 0 warm hit");
    assert_eq!(
        cache.stats(),
        (1, 1, 0),
        "ReadOnly must reuse warm SharedChunkCache entries"
    );
    assert!((chunk0_hit.sample_f64(3, 7).expect("valid warm") - expected).abs() < 1e-6);

    // Partial corner tile (32..40, 32..40) reads accurately without overrun.
    let corner = tiff
        .read_region_chunk(
            veldmap_raster::stream_spec_for_band(BandKey::Index(0), PixelFormat::R32Float),
            plans[8].chunk_index,
            ChunkCachePolicy::ReadOnly,
            &ctx,
        )
        .expect("read corner tile");
    let expected_corner = (39.0_f64 + 39.0).mul_add(0.01, 1.0);
    assert!((corner.sample_f64(39, 39).expect("corner pixel") - expected_corner).abs() < 1e-5);
    assert_eq!(corner.sample_f64(40, 39), None);
}

#[test]
fn stripped_u32_region_reader_preserves_f64_precision_and_honors_cancel() {
    let dir = TempTestDir::new("u32");
    let path = dir.path().join("stripped_u32.tif");
    // Value > 2^24 (16_777_217) cannot be represented exactly in f32!
    let exact_big: u32 = 16_777_217;
    write_stripped_u32_geotiff(&path, 16, 16, 4, |x, y| exact_big + x + y * 16)
        .expect("write stripped u32");
    let tiff = open_mem_tiff(std::fs::read(&path).expect("read bytes"));

    let budget = MemoryBudget::default();
    let cache = SharedChunkCache::new(budget.decoded_chunk_cache_bytes);
    let tracker = DecodeBudgetTracker::new(budget.decode_working_bytes);
    let cancel = CancelToken::new();
    let ctx = DecodeContext {
        chunk_cache: &cache,
        budget_tracker: &tracker,
        budget: &budget,
        cancel: &cancel,
        nodata_override: veldmap_core::tile::NodataOverride::Source,
    };

    let plans = tiff
        .plan_region_chunks(
            veldmap_raster::stream_spec_for_band(BandKey::Index(0), PixelFormat::R32Float),
            PixelRect::new(0, 0, 16, 16),
        )
        .expect("plan strips");
    assert_eq!(plans.len(), 4);

    let chunk = tiff
        .read_region_chunk(
            veldmap_raster::stream_spec_for_band(BandKey::Index(0), PixelFormat::R32Float),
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
            veldmap_raster::stream_spec_for_band(BandKey::Index(0), PixelFormat::R32Float),
            plans[1].chunk_index,
            ChunkCachePolicy::ReadOnly,
            &ctx,
        )
        .expect_err("cancelled read must fail");
    assert!(err.is_cancelled());
}

#[test]
fn scl_region_reader_preserves_class_zero_and_batches_chunks() {
    let dir = TempTestDir::new("scl");
    let path = dir.path().join("scl.tif");
    write_tiled_scl_u8_geotiff(&path, 32, 32, 16, 20.0, |x, _y| match x % 3 {
        0 => 0, // ESA No Data (also GDAL_NODATA = 0)
        1 => 4, // Vegetation
        _ => 9, // Cloud High Probability
    })
    .expect("write scl");
    let tiff = open_mem_tiff(std::fs::read(&path).expect("read bytes"));

    let budget = MemoryBudget::default();
    let cache = SharedChunkCache::new(budget.decoded_chunk_cache_bytes);
    let tracker = DecodeBudgetTracker::new(budget.decode_working_bytes);
    let cancel = CancelToken::new();
    let ctx = DecodeContext {
        chunk_cache: &cache,
        budget_tracker: &tracker,
        budget: &budget,
        cancel: &cancel,
        nodata_override: veldmap_core::tile::NodataOverride::Source,
    };

    let plans = tiff
        .plan_region_chunks(
            veldmap_raster::stream_spec_for_band(BandKey::Index(0), PixelFormat::R8Uint),
            PixelRect::new(0, 0, 32, 32),
        )
        .expect("plan scl");
    assert_eq!(plans.len(), 4);
    let batches = batch_region_chunk_plans(&plans, 64 * 1024, 64 * 1024);
    assert!(!batches.is_empty());

    let chunk = tiff
        .read_region_chunk(
            veldmap_raster::stream_spec_for_band(BandKey::Index(0), PixelFormat::R8Uint),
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

#[test]
fn sparse_categorical_chunk_preserves_is_sparse_across_readwrite_and_cached_reads() {
    use std::io::Cursor;
    use tiff::encoder::TiffEncoder;
    use tiff::tags::Tag;

    let mut raw = Cursor::new(Vec::<u8>::new());
    {
        let mut enc = TiffEncoder::new(&mut raw).expect("tiff encoder");
        let mut dir = enc.image_directory().expect("image dir");
        dir.write_tag(Tag::ImageWidth, 32u32).expect("w");
        dir.write_tag(Tag::ImageLength, 16u32).expect("h");
        dir.write_tag(Tag::BitsPerSample, 8u16).expect("bps");
        dir.write_tag(Tag::Compression, 1u16).expect("comp");
        dir.write_tag(Tag::PhotometricInterpretation, 1u16)
            .expect("photo");
        dir.write_tag(Tag::SamplesPerPixel, 1u16).expect("spp");
        dir.write_tag(Tag::TileWidth, 16u32).expect("tw");
        dir.write_tag(Tag::TileLength, 16u32).expect("th");
        // Tile 0 is sparse (offset=0, byte_count=0); tile 1 holds class 4.
        let tile1 = vec![4u8; 16 * 16];
        let off1 = dir.write_data(&tile1[..]).expect("write tile 1") as u32;
        dir.write_tag(Tag::TileOffsets, &[0u32, off1][..])
            .expect("offsets");
        dir.write_tag(Tag::TileByteCounts, &[0u32, tile1.len() as u32][..])
            .expect("counts");
        let geokeys: [u16; 16] = [1, 1, 0, 3, 1024, 0, 1, 1, 1025, 0, 1, 1, 3072, 0, 1, 32637];
        dir.write_tag(Tag::GeoKeyDirectoryTag, &geokeys[..])
            .expect("geokeys");
        dir.write_tag(Tag::ModelPixelScaleTag, &[10.0_f64, 10.0, 0.0][..])
            .expect("scale");
        dir.write_tag(
            Tag::ModelTiepointTag,
            &[0.0_f64, 0.0, 0.0, 500_000.0, 5_250_000.0, 0.0][..],
        )
        .expect("tiepoint");
        dir.finish().expect("finish tiff");
    }

    let tiff = open_mem_tiff(raw.into_inner());
    let budget = MemoryBudget::default();
    let cache = SharedChunkCache::new(budget.decoded_chunk_cache_bytes);
    let tracker = DecodeBudgetTracker::new(budget.decode_working_bytes);
    let cancel = CancelToken::new();
    let ctx = DecodeContext {
        chunk_cache: &cache,
        budget_tracker: &tracker,
        budget: &budget,
        cancel: &cancel,
        nodata_override: veldmap_core::tile::NodataOverride::Source,
    };

    // Even if a prior ReadWrite read or viewport tile decode runs, sparse tile 0
    // must report `is_sparse: true` and `sample_u16_raw() == None` (never fabricated class 0).
    for policy in [ChunkCachePolicy::ReadWrite, ChunkCachePolicy::ReadOnly] {
        let sparse = tiff
            .read_region_chunk(
                veldmap_raster::stream_spec_for_band(BandKey::Index(0), PixelFormat::R8Uint),
                0,
                policy,
                &ctx,
            )
            .expect("read sparse tile 0");
        assert!(matches!(
            sparse.values,
            RegionChunkValues::CategoricalU16 {
                is_sparse: true,
                ..
            }
        ));
        assert_eq!(sparse.sample_u16_raw(0, 0), None);
    }

    let populated = tiff
        .read_region_chunk(
            veldmap_raster::stream_spec_for_band(BandKey::Index(0), PixelFormat::R8Uint),
            1,
            ChunkCachePolicy::ReadWrite,
            &ctx,
        )
        .expect("read populated tile 1");
    assert_eq!(populated.sample_u16_raw(16, 0), Some(4));
}
