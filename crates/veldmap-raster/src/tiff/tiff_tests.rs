use std::io::Cursor;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

use ::tiff::encoder::TiffEncoder;
use veldmap_core::budget::{DecodeBudgetTracker, MemoryBudget};
use veldmap_core::io::testing::MemoryByteSource;
use veldmap_core::io::{ByteSource, IoError};
use veldmap_core::sync::CancelToken;
use veldmap_core::tile::{BandKey, PixelFormat, SourceFingerprint};

use super::TiffSource;
use crate::RasterError;
use crate::pipeline::{
    BandSample, DISPLAY_STREAM_SPEC, DecodeContext, DisplayMapping, RasterSource, SharedChunkCache,
};
use crate::test_support::{TiffIfdHeader, write_ifd_header, write_tile_grid_u32};

struct ControlledTailSource {
    inner: MemoryByteSource,
    threshold: u64,
    armed: AtomicBool,
    hit: AtomicBool,
    fail_tail: AtomicBool,
    tail_reads: AtomicUsize,
    release: CancelToken,
}

impl ByteSource for ControlledTailSource {
    fn len(&self) -> u64 {
        self.inner.len()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8], cancel: &CancelToken) -> Result<usize, IoError> {
        if self.armed.load(Ordering::Acquire)
            && offset.saturating_add(buf.len() as u64) > self.threshold
        {
            self.tail_reads.fetch_add(1, Ordering::AcqRel);
            self.hit.store(true, Ordering::Release);
            while !self.release.is_cancelled() && !cancel.is_cancelled() {
                thread::sleep(Duration::from_millis(2));
            }
            if cancel.is_cancelled() {
                return Err(IoError::Cancelled);
            }
            if self.fail_tail.load(Ordering::Acquire) {
                return Err(IoError::Io(std::io::Error::other("simulated disk fault")));
            }
        }
        self.inner.read_at(offset, buf, cancel)
    }
}

fn tiny_u16_tiff_bytes() -> Vec<u8> {
    let mut file = Cursor::new(Vec::new());
    {
        let mut enc = TiffEncoder::new(&mut file).expect("tiff encoder");
        let mut dir = enc.image_directory().expect("dir");
        write_ifd_header(
            &mut dir,
            &TiffIfdHeader {
                bits_per_sample: &[16],
                ..TiffIfdHeader::gray8(256, 256)
            },
        );
        let samples: Vec<u8> = (0..65_536u32)
            .flat_map(|v| ((v % 4096) as u16).to_le_bytes())
            .collect();
        let _ = write_tile_grid_u32(&mut dir, 256, 256, 1, 1, |_, _| samples.clone());
        dir.finish().expect("finish");
    }
    file.into_inner()
}

#[test]
fn display_mapping_distinguishes_leader_cancel_from_permanent_failure() {
    let raw = tiny_u16_tiff_bytes();
    let budget = MemoryBudget::default();
    let chunk_cache = SharedChunkCache::new(budget.decoded_chunk_cache_bytes);
    let tracker = DecodeBudgetTracker::new(budget.decode_working_bytes);

    // 1. Permanent leader error fans out to current-round follower without a serial retry storm.
    let fail_release = CancelToken::new();
    let fail_gate = Arc::new(ControlledTailSource {
        inner: MemoryByteSource::from_vec(raw.clone()),
        threshold: 64 * 1024,
        armed: AtomicBool::new(false),
        hit: AtomicBool::new(false),
        fail_tail: AtomicBool::new(true),
        tail_reads: AtomicUsize::new(0),
        release: fail_release.clone(),
    });
    let fail_src = Arc::new(
        TiffSource::open(
            Arc::clone(&fail_gate) as Arc<dyn ByteSource>,
            SourceFingerprint::from_digest([7u8; 32]),
            &budget,
            &CancelToken::new(),
        )
        .expect("open u16"),
    );
    fail_gate.armed.store(true, Ordering::Release);

    let f_leader = {
        let s = Arc::clone(&fail_src);
        let t = tracker.clone();
        let c_cache = SharedChunkCache::new(budget.decoded_chunk_cache_bytes);
        thread::spawn(move || {
            let cancel = CancelToken::new();
            let ctx = DecodeContext {
                chunk_cache: &c_cache,
                budget_tracker: &t,
                budget: &budget,
                cancel: &cancel,
                nodata_override: veldmap_core::tile::NodataOverride::Source,
            };
            s.display_mapping(&ctx)
        })
    };
    while !fail_gate.hit.load(Ordering::Acquire) {
        thread::sleep(Duration::from_millis(2));
    }
    let f_follower = {
        let s = Arc::clone(&fail_src);
        let t = tracker.clone();
        let c_cache = SharedChunkCache::new(budget.decoded_chunk_cache_bytes);
        thread::spawn(move || {
            let cancel = CancelToken::new();
            let ctx = DecodeContext {
                chunk_cache: &c_cache,
                budget_tracker: &t,
                budget: &budget,
                cancel: &cancel,
                nodata_override: veldmap_core::tile::NodataOverride::Source,
            };
            s.display_mapping(&ctx)
        })
    };
    thread::sleep(Duration::from_millis(15));
    fail_release.cancel();
    let leader_err = f_leader
        .join()
        .expect("join leader")
        .expect_err("leader fails");
    let follower_err = f_follower
        .join()
        .expect("join follower")
        .expect_err("follower receives error directly");
    assert!(!leader_err.is_cancelled());
    assert!(!follower_err.is_cancelled());
    assert_eq!(
        fail_gate.tail_reads.load(Ordering::Acquire),
        1,
        "permanent error must not trigger serial follower retries"
    );

    // 2. Leader cancellation allows an uncancelled follower to elect itself and succeed.
    let cancel_release = CancelToken::new();
    let cancel_gate = Arc::new(ControlledTailSource {
        inner: MemoryByteSource::from_vec(raw),
        threshold: 64 * 1024,
        armed: AtomicBool::new(false),
        hit: AtomicBool::new(false),
        fail_tail: AtomicBool::new(false),
        tail_reads: AtomicUsize::new(0),
        release: cancel_release.clone(),
    });
    let cancel_src = Arc::new(
        TiffSource::open(
            Arc::clone(&cancel_gate) as Arc<dyn ByteSource>,
            SourceFingerprint::from_digest([8u8; 32]),
            &budget,
            &CancelToken::new(),
        )
        .expect("open u16 for cancel retry"),
    );
    cancel_gate.armed.store(true, Ordering::Release);

    let leader_cancel = CancelToken::new();
    let c_leader = {
        let s = Arc::clone(&cancel_src);
        let t = tracker.clone();
        let lc = leader_cancel.clone();
        let c_cache = SharedChunkCache::new(budget.decoded_chunk_cache_bytes);
        thread::spawn(move || {
            let ctx = DecodeContext {
                chunk_cache: &c_cache,
                budget_tracker: &t,
                budget: &budget,
                cancel: &lc,
                nodata_override: veldmap_core::tile::NodataOverride::Source,
            };
            s.display_mapping(&ctx)
        })
    };
    while !cancel_gate.hit.load(Ordering::Acquire) {
        thread::sleep(Duration::from_millis(2));
    }
    let barrier = Arc::new(Barrier::new(2));
    let c_follower = {
        let s = Arc::clone(&cancel_src);
        let t = tracker.clone();
        let b = Arc::clone(&barrier);
        let c_cache = SharedChunkCache::new(budget.decoded_chunk_cache_bytes);
        thread::spawn(move || {
            b.wait();
            let cancel = CancelToken::new();
            let ctx = DecodeContext {
                chunk_cache: &c_cache,
                budget_tracker: &t,
                budget: &budget,
                cancel: &cancel,
                nodata_override: veldmap_core::tile::NodataOverride::Source,
            };
            s.display_mapping(&ctx)
        })
    };
    barrier.wait();
    thread::sleep(Duration::from_millis(15));
    // Cancel the leader while releasing the gate for the uncancelled follower's retry.
    cancel_gate.armed.store(false, Ordering::Release);
    leader_cancel.cancel();
    assert!(matches!(
        c_leader.join().expect("join cancelled leader"),
        Err(RasterError::Cancelled)
    ));
    let mapping = c_follower
        .join()
        .expect("join retried follower")
        .expect("uncancelled follower succeeds after leader cancel");
    assert_ne!(mapping, DisplayMapping::identity(None));

    // 3. Cached Ready mapping is served immediately for subsequent calls.
    let ctx = DecodeContext {
        chunk_cache: &chunk_cache,
        budget_tracker: &tracker,
        budget: &budget,
        cancel: &CancelToken::new(),
        nodata_override: veldmap_core::tile::NodataOverride::Source,
    };
    assert_eq!(cancel_src.display_mapping(&ctx).expect("cached"), mapping);
}

#[test]
fn waiting_for_display_mapping_wakes_immediately_on_caller_cancel() {
    let raw = tiny_u16_tiff_bytes();
    let release = CancelToken::new();
    let gate = Arc::new(ControlledTailSource {
        inner: MemoryByteSource::from_vec(raw),
        threshold: 64 * 1024,
        armed: AtomicBool::new(false),
        hit: AtomicBool::new(false),
        fail_tail: AtomicBool::new(false),
        tail_reads: AtomicUsize::new(0),
        release: release.clone(),
    });
    let budget = MemoryBudget::default();
    let src = Arc::new(
        TiffSource::open(
            Arc::clone(&gate) as Arc<dyn ByteSource>,
            SourceFingerprint::from_digest([9u8; 32]),
            &budget,
            &CancelToken::new(),
        )
        .expect("open 16-bit"),
    );
    gate.armed.store(true, Ordering::Release);

    let chunk_cache = Arc::new(SharedChunkCache::new(budget.decoded_chunk_cache_bytes));
    let tracker = Arc::new(DecodeBudgetTracker::new(budget.decode_working_bytes));

    let leader = {
        let src = Arc::clone(&src);
        let cache = Arc::clone(&chunk_cache);
        let tracker = Arc::clone(&tracker);
        let b = budget;
        thread::spawn(move || {
            let cancel = CancelToken::new();
            let ctx = DecodeContext {
                chunk_cache: &cache,
                budget_tracker: &tracker,
                budget: &b,
                cancel: &cancel,
                nodata_override: veldmap_core::tile::NodataOverride::Source,
            };
            src.decode_pointwise_tile(DISPLAY_STREAM_SPEC, 0, 0, 0, &ctx)
        })
    };

    while !gate.hit.load(Ordering::Acquire) {
        thread::sleep(Duration::from_millis(2));
    }

    let waiter_cancel = CancelToken::new();
    let waiter = {
        let src = Arc::clone(&src);
        let cache = Arc::clone(&chunk_cache);
        let tracker = Arc::clone(&tracker);
        let c = waiter_cancel.clone();
        let b = budget;
        thread::spawn(move || {
            let ctx = DecodeContext {
                chunk_cache: &cache,
                budget_tracker: &tracker,
                budget: &b,
                cancel: &c,
                nodata_override: veldmap_core::tile::NodataOverride::Source,
            };
            src.decode_pointwise_tile(DISPLAY_STREAM_SPEC, 0, 0, 0, &ctx)
        })
    };
    thread::sleep(Duration::from_millis(15));
    waiter_cancel.cancel();
    let waiter_res = waiter.join().expect("join waiter");
    assert!(matches!(waiter_res, Err(RasterError::Cancelled)));

    release.cancel();
    assert!(leader.join().expect("join leader").is_ok());
}

#[test]
fn sample_band_rejects_unsupported_spec_without_io_and_enforces_output_working_cap() {
    let raw = tiny_u16_tiff_bytes();
    let gate = Arc::new(ControlledTailSource {
        inner: MemoryByteSource::from_vec(raw),
        threshold: 64 * 1024,
        armed: AtomicBool::new(false),
        hit: AtomicBool::new(false),
        fail_tail: AtomicBool::new(false),
        tail_reads: AtomicUsize::new(0),
        release: CancelToken::new(),
    });
    let budget = MemoryBudget::default();
    let src = TiffSource::open(
        Arc::clone(&gate) as Arc<dyn ByteSource>,
        SourceFingerprint::from_digest([10u8; 32]),
        &budget,
        &CancelToken::new(),
    )
    .expect("open u16");
    gate.armed.store(true, Ordering::Release);

    let chunk_cache = SharedChunkCache::new(budget.decoded_chunk_cache_bytes);
    let tracker = DecodeBudgetTracker::new(budget.decode_working_bytes);
    let cancel = CancelToken::new();
    let ctx = DecodeContext {
        chunk_cache: &chunk_cache,
        budget_tracker: &tracker,
        budget: &budget,
        cancel: &cancel,
        nodata_override: veldmap_core::tile::NodataOverride::Source,
    };

    // U16 source queried as R8Uint is incompatible: must return Unavailable
    // upfront without touching the underlying chunk data.
    assert_eq!(
        src.sample_band(
            crate::pipeline::stream_spec_for_band(BandKey::Index(0), PixelFormat::R8Uint),
            0,
            0,
            &ctx
        )
        .expect("unsupported spec returns Unavailable"),
        BandSample::Unavailable
    );
    assert_eq!(gate.tail_reads.load(Ordering::Acquire), 0);

    // 256x256 U16 raw chunk is 128 KiB, but decoded R32Float output is 256 KiB.
    // A chunk cache cap of 192 KiB sits between raw (128 KiB) and decoded
    // (256 KiB) and must reject upfront with LimitExceeded.
    let mut tight_budget = budget;
    tight_budget.decoded_chunk_cache_bytes = 192 * 1024;
    let tight_ctx = DecodeContext {
        chunk_cache: &chunk_cache,
        budget_tracker: &tracker,
        budget: &tight_budget,
        cancel: &cancel,
        nodata_override: veldmap_core::tile::NodataOverride::Source,
    };
    assert!(matches!(
        src.sample_band(
            crate::pipeline::stream_spec_for_band(BandKey::Index(0), PixelFormat::R32Float),
            0,
            0,
            &tight_ctx
        ),
        Err(RasterError::LimitExceeded { .. })
    ));
    assert_eq!(gate.tail_reads.load(Ordering::Acquire), 0);
}

#[test]
fn nodata_override_isolates_chunk_cache_revs_and_applies_value_and_disabled() {
    use crate::pipeline::ChunkCachePolicy;
    use veldmap_core::tile::NodataOverride;

    let mut bytes_cursor = Cursor::new(Vec::new());
    {
        let spec = super::Float32GeoTiffSpec {
            width: 8,
            height: 8,
            rows_per_strip: 8,
            compression: super::GeoTiffCompression::Deflate,
            use_predictor3: true,
            raster_type: super::GeoTiffRasterType::PixelIsArea,
            pixel_affine: [10.0, 0.0, 500_000.0, 0.0, -10.0, 5_250_000.0],
            crs: veldmap_core::geo::ExportCrs::ProjectedEpsg {
                code: 32637,
                label: "EPSG:32637".to_owned(),
            },
            nodata: Some(-9999.0),
            units: None,
            description: None,
        };
        let mut writer = super::Float32GeoTiffWriter::new(&mut bytes_cursor, spec).expect("writer");
        let mut px = vec![5.0_f32; 64];
        px[0] = -9999.0; // declared source nodata
        px[1] = 0.0; // candidate user nodata override
        writer.write_strip(&px).expect("strip");
        writer.finish().expect("finish");
    }

    let budget = MemoryBudget::default();
    let cancel = CancelToken::new();
    let src = TiffSource::open(
        Arc::new(MemoryByteSource::from_vec(bytes_cursor.into_inner())),
        SourceFingerprint::from_digest([55u8; 32]),
        &budget,
        &cancel,
    )
    .expect("open");

    let chunk_cache = SharedChunkCache::new(budget.decoded_chunk_cache_bytes);
    let tracker = DecodeBudgetTracker::new(budget.decode_working_bytes);
    let base_spec = crate::pipeline::stream_spec_for_band(BandKey::Index(0), PixelFormat::R32Float);

    let scalar = |v: f64| BandSample::Scalar {
        raw: v,
        physical: v,
    };

    // 1. Source mode: pixel (0,0) = -9999 is Nodata; pixel (1,0) = 0.0 is valid.
    let ctx_src = DecodeContext::new(&chunk_cache, &tracker, &budget, &cancel);
    assert_eq!(
        src.sample_band(base_spec, 0, 0, &ctx_src).expect("s0"),
        BandSample::Nodata
    );
    assert_eq!(
        src.sample_band(base_spec, 1, 0, &ctx_src).expect("s1"),
        scalar(0.0)
    );

    // 2. Value(0.0) override on SAME shared chunk cache: pixel (1,0) becomes Nodata,
    //    and pixel (0,0) = -9999 becomes finite because Value replaces source nodata.
    let spec_zero = base_spec.with_nodata_override(NodataOverride::Value(0.0));
    assert_ne!(spec_zero.decode_rev, base_spec.decode_rev);
    let ctx_zero = DecodeContext::new(&chunk_cache, &tracker, &budget, &cancel)
        .with_nodata_override(NodataOverride::Value(0.0));
    assert_eq!(
        src.sample_band(spec_zero, 1, 0, &ctx_zero).expect("z1"),
        BandSample::Nodata
    );
    assert_eq!(
        src.sample_band(spec_zero, 0, 0, &ctx_zero).expect("z0"),
        scalar(-9999.0)
    );
    let chunk_zero = src
        .read_region_chunk(spec_zero, 0, ChunkCachePolicy::ReadWrite, &ctx_zero)
        .expect("chunk zero");
    assert!(chunk_zero.sample_f64(1, 0).is_none());
    assert_eq!(chunk_zero.sample_f64(0, 0), Some(-9999.0));

    // 3. Disabled override: both -9999 and 0.0 are finite values.
    let spec_off = base_spec.with_nodata_override(NodataOverride::Disabled);
    let ctx_off = DecodeContext::new(&chunk_cache, &tracker, &budget, &cancel)
        .with_nodata_override(NodataOverride::Disabled);
    assert_eq!(
        src.sample_band(spec_off, 0, 0, &ctx_off).expect("off0"),
        scalar(-9999.0)
    );
    assert_eq!(
        src.sample_band(spec_off, 1, 0, &ctx_off).expect("off1"),
        scalar(0.0)
    );

    // 4. Re-querying original Source rev still returns original cached interpretation (no aliasing).
    assert_eq!(
        src.sample_band(base_spec, 0, 0, &ctx_src).expect("re0"),
        BandSample::Nodata
    );
    assert_eq!(
        src.sample_band(base_spec, 1, 0, &ctx_src).expect("re1"),
        scalar(0.0)
    );
}

#[test]
fn sample_band_falls_back_to_cached_overview_ifd_with_zero_remote_io_while_base_cached_stays_strict()
 {
    struct CountingRemoteByteSource {
        inner: MemoryByteSource,
        reads: AtomicUsize,
    }

    impl ByteSource for CountingRemoteByteSource {
        fn len(&self) -> u64 {
            self.inner.len()
        }

        fn is_remote(&self) -> bool {
            true
        }

        fn read_at(
            &self,
            offset: u64,
            buf: &mut [u8],
            cancel: &CancelToken,
        ) -> Result<usize, IoError> {
            self.reads.fetch_add(1, Ordering::AcqRel);
            self.inner.read_at(offset, buf, cancel)
        }
    }

    // Build a 2-IFD tiled remote GeoTIFF:
    //   IFD 0 (base):     1024x1024 Float32 (value = 100.0)
    //   IFD 1 (overview):  512x512  Float32 (value = 250.0, NewSubfileType = 1)
    let mut file = Cursor::new(Vec::new());
    {
        let mut enc = TiffEncoder::new(&mut file).expect("tiff encoder");
        {
            let mut dir0 = enc.image_directory().expect("dir0");
            write_ifd_header(
                &mut dir0,
                &TiffIfdHeader {
                    bits_per_sample: &[32],
                    sample_format: Some(3), // IEEE float
                    ..TiffIfdHeader::gray8(1024, 1024)
                },
            );
            let tile_bytes: Vec<u8> = std::iter::repeat_n(100.0_f32.to_le_bytes(), 256 * 256)
                .flatten()
                .collect();
            let _ = write_tile_grid_u32(&mut dir0, 256, 256, 4, 4, |_, _| tile_bytes.clone());
            dir0.finish().expect("finish dir0");
        }
        {
            let mut dir1 = enc.image_directory().expect("dir1");
            write_ifd_header(
                &mut dir1,
                &TiffIfdHeader {
                    bits_per_sample: &[32],
                    sample_format: Some(3), // IEEE float
                    ..TiffIfdHeader::gray8(512, 512)
                },
            );
            dir1.write_tag(::tiff::tags::Tag::NewSubfileType, 1u32)
                .expect("overview subfile tag");
            let tile_bytes: Vec<u8> = std::iter::repeat_n(250.0_f32.to_le_bytes(), 256 * 256)
                .flatten()
                .collect();
            let _ = write_tile_grid_u32(&mut dir1, 256, 256, 2, 2, |_, _| tile_bytes.clone());
            dir1.finish().expect("finish dir1");
        }
    }

    let remote = Arc::new(CountingRemoteByteSource {
        inner: MemoryByteSource::from_vec(file.into_inner()),
        reads: AtomicUsize::new(0),
    });
    let budget = MemoryBudget::default();
    let cancel = CancelToken::new();
    let src = TiffSource::open(
        Arc::clone(&remote) as Arc<dyn ByteSource>,
        SourceFingerprint::from_digest([77u8; 32]),
        &budget,
        &cancel,
    )
    .expect("open 2-ifd remote cog");
    assert_eq!(src.overview_count(), 1);

    let chunk_cache = SharedChunkCache::new(budget.decoded_chunk_cache_bytes);
    let tracker = DecodeBudgetTracker::new(budget.decode_working_bytes);
    let ctx = DecodeContext::new(&chunk_cache, &tracker, &budget, &cancel);
    let spec = crate::pipeline::stream_spec_for_band(BandKey::Index(0), PixelFormat::R32Float);

    // Warm ONLY overview IFD 1 via pyramid level 1 tile decode (base IFD 0 remains uncached).
    let _tile = src
        .decode_pointwise_tile(spec, 1, 0, 0, &ctx)
        .expect("decode overview level 1 tile");
    remote.reads.store(0, Ordering::Release);

    // 1. Hover `sample_band` falls back to cached overview IFD 1 with ZERO remote reads!
    let hover_sample = src
        .sample_band(spec, 128, 128, &ctx)
        .expect("hover sample via cached overview");
    assert_eq!(
        hover_sample,
        BandSample::Scalar {
            raw: 250.0,
            physical: 250.0,
        }
    );
    assert_eq!(
        remote.reads.load(Ordering::Acquire),
        0,
        "overview-IFD hover fallback must perform 0 HTTP/remote reads"
    );

    // 2. Click-to-Inspect `sample_band_base_cached` stays strict on base IFD 0 (returns Unavailable
    //    with 0 reads so clicks proceed to fetch exact native base resolution instead of overview).
    let base_only = src
        .sample_band_base_cached(spec, 128, 128, &ctx)
        .expect("base-only cached probe");
    assert_eq!(base_only, BandSample::Unavailable);
    assert_eq!(remote.reads.load(Ordering::Acquire), 0);
}
