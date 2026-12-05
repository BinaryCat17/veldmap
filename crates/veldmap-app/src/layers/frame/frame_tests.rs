use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use veldmap_core::clock::{SceneClock, SceneEpochComparison, UtcDate};
use veldmap_core::geo::{Camera, Frame};
use veldmap_core::tile::{
    BandKey, DecodedTile, PixelFormat, SourceFingerprint, SourceId, StreamKey, TileKey, TileScheme,
    TileStreamSpec,
};
use veldmap_raster::{
    BandInfo, BandSample, DecodeContext, LevelPlan, PyramidMeta, RasterDescription, RasterError,
    RasterSource, SampleType, ServeMode, TileEmit,
};

use crate::gpu_tiles::GpuTileCache;
use crate::layers::asset::{GeoBinding, LayerOrigin, RasterAsset};
use crate::layers::band_math::BandMathStyle;
use crate::layers::mosaic::{
    CatalogMosaicCompareMode, CatalogMosaicLens, CatalogMosaicOpenRequest, CatalogSceneSlotKey,
    CatalogStreamKind, CatalogTemporalMosaic, SceneProvenance,
};
use crate::layers::scene_content::SceneContent;
use crate::render::{DrawOverlayContent, clamp_to_primary_backends};

use super::catalog_mosaic::{
    PreparedCatalogMosaicPlan, finish_catalog_mosaic_layer, prepare_ready_slots_within_budget,
};
use super::{
    BandEpochSource, BandEpochSyncPolicy, LayerFrameCtx, PrepareFrameCtx, PreparedAssetPlan,
    PreparedBandPlan, PreparedEpochPlan, ancestor_at_least_level, basemap_hold_max_carrier_level,
    finish_band_epoch_with_policy, lean_remote_ladder,
};

struct SyntheticPyramidSource {
    fingerprint: SourceFingerprint,
    source_id: SourceId,
    desc: RasterDescription,
}

impl SyntheticPyramidSource {
    fn new(key: &str, width: u32, height: u32, max_level: u8) -> Arc<Self> {
        let mut digest = [0u8; 32];
        for (i, &b) in key.as_bytes().iter().take(32).enumerate() {
            digest[i] = b;
        }
        let fingerprint = SourceFingerprint::from_digest(digest);
        let source_id = SourceId::from_stable_key(key);
        let levels = (0..=max_level)
            .map(|_| LevelPlan {
                serve: ServeMode::Pointwise,
                estimated_peak_bytes: 1024,
                fits: true,
            })
            .collect();
        let desc = RasterDescription {
            width,
            height,
            bands: vec![BandInfo {
                band_key: BandKey::Index(0),
                index: 0,
                name: Some(key.to_owned()),
                units: None,
                pixel_format: PixelFormat::R32Float,
                sample_type: SampleType::F32,
                scale: 1.0,
                offset: 0.0,
                has_embedded_scale_offset: false,
                nodata: None,
                channels: 1,
                has_alpha: false,
                has_sparse_chunks: false,
            }],
            ties: Vec::new(),
            placement: None,
            geographic_crs: None,
            vertical_datum: None,
            vertical_units: None,
            vertical_units_explicit: false,
            binding_trouble: None,
            levels,
        };
        Arc::new(Self {
            fingerprint,
            source_id,
            desc,
        })
    }
}

impl RasterSource for SyntheticPyramidSource {
    fn fingerprint(&self) -> SourceFingerprint {
        self.fingerprint
    }

    fn source_id(&self) -> SourceId {
        self.source_id
    }

    fn description(&self) -> &RasterDescription {
        &self.desc
    }

    fn pyramid_meta(&self, spec: TileStreamSpec) -> Result<PyramidMeta, RasterError> {
        Ok(PyramidMeta {
            source: self.source_id,
            spec,
            levels: self.desc.levels.clone(),
        })
    }

    fn pass_peak_bytes(&self, _spec: TileStreamSpec) -> u64 {
        1024
    }

    fn produce_pass(
        &self,
        _spec: TileStreamSpec,
        _ctx: &DecodeContext<'_>,
        _emit: TileEmit<'_>,
    ) -> Result<(), RasterError> {
        Ok(())
    }

    fn decode_pointwise_tile(
        &self,
        _spec: TileStreamSpec,
        _level: u8,
        _tx: u32,
        _ty: u32,
        _ctx: &DecodeContext<'_>,
    ) -> Result<DecodedTile, RasterError> {
        Err(RasterError::Decode(
            "synthetic source does not decode".to_owned(),
        ))
    }

    fn sample_band(
        &self,
        _spec: TileStreamSpec,
        _px: u32,
        _py: u32,
        _ctx: &DecodeContext<'_>,
    ) -> Result<BandSample, RasterError> {
        Ok(BandSample::Nodata)
    }
}

fn shared_test_gpu_device() -> Option<&'static (wgpu::Device, wgpu::Queue)> {
    static DEVICE: OnceLock<Option<(wgpu::Device, wgpu::Queue)>> = OnceLock::new();
    DEVICE
        .get_or_init(|| {
            let mut desc = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
            desc.backends = clamp_to_primary_backends(desc.backends);
            let instance = wgpu::Instance::new(desc);
            let adapter = pollster::block_on(async {
                if let Ok(a) = instance
                    .request_adapter(&wgpu::RequestAdapterOptions {
                        power_preference: wgpu::PowerPreference::HighPerformance,
                        compatible_surface: None,
                        force_fallback_adapter: false,
                        ..Default::default()
                    })
                    .await
                {
                    return Some(a);
                }
                instance
                    .request_adapter(&wgpu::RequestAdapterOptions {
                        power_preference: wgpu::PowerPreference::None,
                        compatible_surface: None,
                        force_fallback_adapter: true,
                        ..Default::default()
                    })
                    .await
                    .ok()
            })?;
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                label: Some("frame sync test device"),
                required_features: wgpu::Features::empty(),
                required_limits: wgpu::Limits::default().using_resolution(adapter.limits()),
                memory_hints: wgpu::MemoryHints::default(),
                trace: wgpu::Trace::Off,
                experimental_features: wgpu::ExperimentalFeatures::disabled(),
            }))
            .ok()
        })
        .as_ref()
}

fn make_synthetic_asset_with_frame(
    key: &str,
    max_level: u8,
    relaid: u64,
    frame: Frame,
) -> RasterAsset {
    let width = 512u32 << max_level;
    let height = 512u32 << max_level;
    let source = SyntheticPyramidSource::new(key, width, height, max_level);
    let spec = TileStreamSpec {
        band: BandKey::Index(0),
        format: PixelFormat::R32Float,
        gutter: 0,
        decode_rev: 0,
    };
    let meta = source.pyramid_meta(spec).expect("meta");
    let geo = GeoBinding::new(frame, width, height, max_level, None, relaid);
    RasterAsset::new(
        key.to_owned(),
        LayerOrigin::Local {
            path: PathBuf::from(format!("{key}.tif")),
        },
        source,
        geo,
        meta,
    )
}

fn make_synthetic_asset(key: &str, max_level: u8, relaid: u64) -> RasterAsset {
    let frame = Frame::quad([(47.0, 8.0), (47.0, 9.0), (46.0, 9.0), (46.0, 8.0)]).expect("frame");
    make_synthetic_asset_with_frame(key, max_level, relaid, frame)
}

fn upload_f32_tile(
    gpu_cache: &mut GpuTileCache,
    gpu: &(wgpu::Device, wgpu::Queue),
    asset: &RasterAsset,
    level: u8,
    cell: (u32, u32),
    val: f32,
) -> TileKey {
    let (device, queue) = gpu;
    let key = asset.meta().tile_key(level, cell.0, cell.1);
    let mut bytes = Vec::with_capacity(4 * 4 * 4);
    for _ in 0..16 {
        bytes.extend_from_slice(&val.to_le_bytes());
    }
    let decoded = DecodedTile::try_new(4, 4, PixelFormat::R32Float, bytes).expect("decoded f32");
    gpu_cache
        .upload_and_insert(device, queue, key, &decoded)
        .expect("upload tile");
    key
}

fn make_plan(asset: &RasterAsset, target_level: u8, cells: Vec<(u32, u32)>) -> PreparedAssetPlan {
    let desc = asset.description();
    PreparedAssetPlan {
        img_w: desc.width,
        img_h: desc.height,
        target_level,
        target_cells: cells.clone(),
        ladder_cells: vec![(target_level, cells)],
    }
}

#[test]
fn lean_remote_ladder_and_basemap_hold_floor_behave_cleanly() {
    // 10 m Sentinel-2 (max=5): stride-2 skips intermediate rungs 4, 3, 1.
    assert_eq!(lean_remote_ladder(&[5, 4, 3, 2, 1, 0]), vec![5, 2, 0]);
    assert_eq!(lean_remote_ladder(&[5, 4, 3, 2, 1]), vec![5, 3, 1]);
    assert_eq!(lean_remote_ladder(&[5, 4, 3, 2]), vec![5, 2]);
    assert_eq!(lean_remote_ladder(&[5, 4, 3]), vec![5, 3]);
    // 20 m Sentinel-2 SCL/B11/B12 (max=4): aligns on rung 2 and 0 with 10 m bands.
    assert_eq!(lean_remote_ladder(&[4, 3, 2, 1, 0]), vec![4, 2, 0]);
    // Small pyramids stay compact.
    assert_eq!(lean_remote_ladder(&[2, 1, 0]), vec![2, 0]);
    assert_eq!(lean_remote_ladder(&[1, 0]), vec![1, 0]);
    assert_eq!(lean_remote_ladder(&[0]), vec![0]);

    // Basemap hold floor: target <= 2 withholds apex > target + 2.
    assert_eq!(basemap_hold_max_carrier_level(0, 5), 2);
    assert_eq!(basemap_hold_max_carrier_level(1, 5), 3);
    assert_eq!(basemap_hold_max_carrier_level(2, 5), 4);
    assert_eq!(basemap_hold_max_carrier_level(3, 5), 5);
    assert_eq!(basemap_hold_max_carrier_level(0, 2), 2);
    assert_eq!(basemap_hold_max_carrier_level(0, 0), 0);

    // Ancestor walking for RasterPyramid increases level and shifts coordinates.
    let leaf = TileKey {
        source: SourceId::from_stable_key("pyr"),
        band: BandKey::Index(0),
        scheme: TileScheme::RasterPyramid { max_level: 5 },
        format: PixelFormat::R32Float,
        gutter: 0,
        decode_rev: 0,
        level: 0,
        x: 8,
        y: 4,
    };
    let anc2 = ancestor_at_least_level(leaf, 2).expect("anc level 2");
    assert_eq!((anc2.level, anc2.x, anc2.y), (2, 2, 1));
    assert!(ancestor_at_least_level(leaf, 6).is_none());
}

#[test]
fn per_band_carrier_sync_prevents_rgb_mismatched_levels_and_enforces_basemap_hold() {
    let Some(gpu) = shared_test_gpu_device() else {
        return;
    };

    let b04 = make_synthetic_asset("sync-b04", 5, 1);
    let b03 = make_synthetic_asset("sync-b03", 5, 2);
    let b02 = make_synthetic_asset("sync-b02", 5, 3);
    let bands = [b04, b03, b02];
    let style = BandMathStyle::from_recipe_id("true_color", None, false);

    // 1. B04 has level 0 ONLY (no level 4 ancestor), while B03 & B02 have level 4 ONLY:
    //    RGB MUST NOT composite mismatched level 0 + level 4 (withholds cell, keeps scheduling).
    let mut gpu_cache = GpuTileCache::new(64 * 1024 * 1024);
    let k04_0 = upload_f32_tile(&mut gpu_cache, gpu, &bands[0], 0, (0, 0), 0.2);
    let _k03_4 = upload_f32_tile(&mut gpu_cache, gpu, &bands[1], 4, (0, 0), 0.2);
    let _k02_4 = upload_f32_tile(&mut gpu_cache, gpu, &bands[2], 4, (0, 0), 0.2);

    let no_in_flight = HashSet::new();
    let run_epoch = |cache: &mut GpuTileCache, policy: BandEpochSyncPolicy| {
        let mut carriers = HashSet::new();
        let mut work = Vec::new();
        let plans = bands
            .iter()
            .map(|a| PreparedBandPlan::single(make_plan(a, 0, vec![(0, 0)])))
            .collect();
        let mut ctx = LayerFrameCtx {
            gpu_cache: cache,
            carrier_keys: &mut carriers,
            scheduled_work: &mut work,
            auto_streaming_halted: false,
            in_flight_streams: &no_in_flight,
        };
        let (epoch, ready) = finish_band_epoch_with_policy(
            BandEpochSource::Assets(&bands),
            None,
            &style,
            plans,
            None,
            policy,
            &mut ctx,
        );
        (epoch, ready, carriers, work.len())
    };

    let (epoch_mismatch, ready_mismatch, carriers_mismatch, work_len) =
        run_epoch(&mut gpu_cache, BandEpochSyncPolicy::default());
    assert!(
        !ready_mismatch,
        "B04@0 + B03@4 + B02@4 with no shared ancestor must NOT composite mismatched levels"
    );
    assert!(epoch_mismatch.bands.iter().all(|b| b.pieces.is_empty()));
    assert_eq!(
        work_len, 3,
        "all 3 bands must stay scheduled while withheld"
    );
    assert!(
        carriers_mismatch.contains(&k04_0),
        "finest tile B04@0 must remain protected in carrier_keys"
    );

    // 2. Add B04@4 ancestor: all 3 RGB bands clamp cleanly to common carrier_level == 4!
    let k04_4 = upload_f32_tile(&mut gpu_cache, gpu, &bands[0], 4, (0, 0), 0.2);
    let (epoch_clamped, ready_clamped, carriers_clamped, _) =
        run_epoch(&mut gpu_cache, BandEpochSyncPolicy::default());
    assert!(ready_clamped, "shared ancestor level 4 should synchronize");
    for band in &epoch_clamped.bands {
        let lvls: Vec<u8> = band.pieces[0]
            .warp
            .patches
            .iter()
            .map(|p| p.carrier_level)
            .collect();
        assert_eq!(lvls, vec![4], "every RGB band must clamp to level 4");
    }
    assert!(carriers_clamped.contains(&k04_0));
    assert!(carriers_clamped.contains(&k04_4));

    // 3. Basemap hold floor (enforce_basemap_hold = true, target = 0, max = 5):
    //    level 5 apex and level 4 MUST NOT present when target == 0; level 2 presents immediately!
    let mut hold_cache = GpuTileCache::new(64 * 1024 * 1024);
    for b in &bands {
        upload_f32_tile(&mut hold_cache, gpu, b, 5, (0, 0), 0.2);
    }
    let hold_policy = BandEpochSyncPolicy {
        min_delta: None,
        enforce_basemap_hold: true,
    };
    let (_, ready_apex, _, hold_work_len) = run_epoch(&mut hold_cache, hold_policy);
    assert!(
        !ready_apex,
        "level 5 (320 m/px) apex tile must NOT present over basemap when target_level == 0"
    );
    assert_eq!(hold_work_len, 3);

    for b in &bands {
        upload_f32_tile(&mut hold_cache, gpu, b, 2, (0, 0), 0.2);
    }
    let (epoch_lvl2, ready_lvl2, _, _) = run_epoch(&mut hold_cache, hold_policy);
    assert!(
        ready_lvl2,
        "synchronized level 2 (40 m/px <= target+2) must present cleanly"
    );
    for band in &epoch_lvl2.bands {
        assert_eq!(band.pieces[0].warp.patches[0].carrier_level, 2);
    }

    // 4. Once B03@0 and B02@0 arrive in gpu_cache, all 3 snap synchronously to level 0!
    upload_f32_tile(&mut gpu_cache, gpu, &bands[1], 0, (0, 0), 0.2);
    upload_f32_tile(&mut gpu_cache, gpu, &bands[2], 0, (0, 0), 0.2);
    let (epoch_sharp, ready_sharp, _, _) = run_epoch(&mut gpu_cache, hold_policy);
    assert!(ready_sharp);
    for band in &epoch_sharp.bands {
        assert_eq!(band.pieces[0].warp.patches[0].carrier_level, 0);
    }
}

#[test]
fn temporal_diff_holds_when_epoch_a_missing_and_syncs_carrier_levels_across_epochs() {
    let Some(gpu) = shared_test_gpu_device() else {
        return;
    };

    let date_a = UtcDate::new(2025, 6, 15).expect("date a");
    let date_b = UtcDate::new(2025, 7, 15).expect("date b");
    let mut clock = SceneClock::from_utc_date(date_b);
    clock.pin_comparison(SceneEpochComparison::from_dates(date_a, date_b));

    let mut mosaic = CatalogTemporalMosaic::from_request(
        CatalogMosaicOpenRequest {
            lens: CatalogMosaicLens::analytical("ndvi"),
            qa_mask_enabled: false,
            compare: CatalogMosaicCompareMode::ScalarDiff,
            ..CatalogMosaicOpenRequest::default()
        },
        clock,
    );

    let key_b = CatalogSceneSlotKey {
        item_id: "S2_EPOCH_B".to_owned(),
        stream_kind: CatalogStreamKind::BandMath("ndvi".to_owned()),
    };
    let key_a = CatalogSceneSlotKey {
        item_id: "S2_EPOCH_A".to_owned(),
        stream_kind: CatalogStreamKind::BandMath("ndvi".to_owned()),
    };
    let prov = |id: &str, date: &str| SceneProvenance {
        scene_id: id.to_owned(),
        date_label: date.to_owned(),
        acquisition_utc: Some(format!("{date}T10:00:00Z")),
        cloud_cover: Some(0.0),
        mgrs_tile: Some("32TLS".to_owned()),
    };

    let b_nir = make_synthetic_asset("diff-b-nir", 5, 10);
    let b_red = make_synthetic_asset("diff-b-red", 5, 11);
    let mut gpu_cache = GpuTileCache::new(64 * 1024 * 1024);
    for lvl in [5u8, 2, 0] {
        upload_f32_tile(&mut gpu_cache, gpu, &b_nir, lvl, (0, 0), 0.7);
        upload_f32_tile(&mut gpu_cache, gpu, &b_red, lvl, (0, 0), 0.1);
    }
    mosaic.insert_test_ready_scene(
        false,
        key_b.clone(),
        SceneContent::BandSet {
            bands: vec![b_nir, b_red],
            qa: None,
        },
        prov("S2_EPOCH_B", "2025-07-15"),
    );

    let build_epoch_plan = |cm: &CatalogTemporalMosaic, key: &CatalogSceneSlotKey| {
        let slot = cm.ready_slot(key).expect("ready slot");
        let SceneContent::BandSet { bands, .. } = &slot.content else {
            panic!("expected BandSet");
        };
        PreparedEpochPlan::BandMath {
            bands: bands
                .iter()
                .map(|a| PreparedBandPlan::single(make_plan(a, 0, vec![(0, 0)])))
                .collect(),
            qa: None,
        }
    };

    let no_in_flight = HashSet::new();
    // 1. Epoch A is completely empty while Epoch B is sharp level 0:
    //    MUST return None (NEVER silently fall back to plain Epoch B NDVI!).
    let mut carriers = HashSet::new();
    let mut work = Vec::new();
    let plan_no_a = PreparedCatalogMosaicPlan {
        settled: true,
        epoch_a: Vec::new(),
        epoch_b: vec![(key_b.clone(), build_epoch_plan(&mosaic, &key_b))],
    };
    let mut ctx = LayerFrameCtx {
        gpu_cache: &mut gpu_cache,
        carrier_keys: &mut carriers,
        scheduled_work: &mut work,
        auto_streaming_halted: false,
        in_flight_streams: &no_in_flight,
    };
    let out_no_a = finish_catalog_mosaic_layer(1, 1.0, &mosaic, plan_no_a, &mut ctx);
    assert!(
        out_no_a.is_none(),
        "ScalarDiff must hold (return None) when Epoch A is empty instead of silently drawing plain Epoch B NDVI"
    );

    // 2. Add Epoch A with ONLY apex level 5 (320 m/px) while Epoch B has {5, 2, 0}:
    //    MUST NOT emit TemporalDiff comparing 320 m Epoch A against 10 m Epoch B!
    let a_nir = make_synthetic_asset("diff-a-nir", 5, 12);
    let a_red = make_synthetic_asset("diff-a-red", 5, 13);
    upload_f32_tile(&mut gpu_cache, gpu, &a_nir, 5, (0, 0), 0.3);
    upload_f32_tile(&mut gpu_cache, gpu, &a_red, 5, (0, 0), 0.2);
    mosaic.insert_test_ready_scene(
        true,
        key_a.clone(),
        SceneContent::BandSet {
            bands: vec![a_nir, a_red],
            qa: None,
        },
        prov("S2_EPOCH_A", "2025-06-15"),
    );

    let plan_a5 = PreparedCatalogMosaicPlan {
        settled: true,
        epoch_a: vec![(key_a.clone(), build_epoch_plan(&mosaic, &key_a))],
        epoch_b: vec![(key_b.clone(), build_epoch_plan(&mosaic, &key_b))],
    };
    let mut carriers2 = HashSet::new();
    let mut work2 = Vec::new();
    let mut ctx2 = LayerFrameCtx {
        gpu_cache: &mut gpu_cache,
        carrier_keys: &mut carriers2,
        scheduled_work: &mut work2,
        auto_streaming_halted: false,
        in_flight_streams: &no_in_flight,
    };
    let out_a5 = finish_catalog_mosaic_layer(1, 1.0, &mosaic, plan_a5, &mut ctx2);
    assert!(
        out_a5.is_none(),
        "ScalarDiff must hold while Epoch A only has level 5 apex (basemap hold + cross-epoch sync)"
    );

    // 3. Upload level 2 for Epoch A: BOTH Epoch A and Epoch B synchronize cleanly at level 2!
    let (a_nir_ref, a_red_ref) = match &mosaic.ready_slot(&key_a).expect("a").content {
        SceneContent::BandSet { bands, .. } => (&bands[0], &bands[1]),
        _ => panic!("expected BandSet"),
    };
    upload_f32_tile(&mut gpu_cache, gpu, a_nir_ref, 2, (0, 0), 0.3);
    upload_f32_tile(&mut gpu_cache, gpu, a_red_ref, 2, (0, 0), 0.2);

    let plan_a2 = PreparedCatalogMosaicPlan {
        settled: true,
        epoch_a: vec![(key_a.clone(), build_epoch_plan(&mosaic, &key_a))],
        epoch_b: vec![(key_b.clone(), build_epoch_plan(&mosaic, &key_b))],
    };
    let mut carriers3 = HashSet::new();
    let mut work3 = Vec::new();
    let mut ctx3 = LayerFrameCtx {
        gpu_cache: &mut gpu_cache,
        carrier_keys: &mut carriers3,
        scheduled_work: &mut work3,
        auto_streaming_halted: false,
        in_flight_streams: &no_in_flight,
    };
    let out_a2 = finish_catalog_mosaic_layer(1, 1.0, &mosaic, plan_a2, &mut ctx3)
        .expect("synchronized level-2 TemporalDiff must emit");
    let DrawOverlayContent::TemporalDiff(diff_layer) = out_a2.content else {
        panic!("expected DrawOverlayContent::TemporalDiff");
    };
    for epoch in diff_layer.epoch_a.iter().chain(diff_layer.epoch_b.iter()) {
        for band in &epoch.bands {
            assert_eq!(
                band.pieces[0].warp.patches[0].carrier_level, 2,
                "Epoch B must clamp to level 2 to match Epoch A in TemporalDiff"
            );
        }
    }

    // 4. Upload level 0 for Epoch A: BOTH epochs snap synchronously to level 0!
    let (a_nir_ref, a_red_ref) = match &mosaic.ready_slot(&key_a).expect("a").content {
        SceneContent::BandSet { bands, .. } => (&bands[0], &bands[1]),
        _ => panic!("expected BandSet"),
    };
    upload_f32_tile(&mut gpu_cache, gpu, a_nir_ref, 0, (0, 0), 0.3);
    upload_f32_tile(&mut gpu_cache, gpu, a_red_ref, 0, (0, 0), 0.2);

    let plan_a0 = PreparedCatalogMosaicPlan {
        settled: true,
        epoch_a: vec![(key_a.clone(), build_epoch_plan(&mosaic, &key_a))],
        epoch_b: vec![(key_b.clone(), build_epoch_plan(&mosaic, &key_b))],
    };
    let mut carriers4 = HashSet::new();
    let mut work4 = Vec::new();
    let mut ctx4 = LayerFrameCtx {
        gpu_cache: &mut gpu_cache,
        carrier_keys: &mut carriers4,
        scheduled_work: &mut work4,
        auto_streaming_halted: false,
        in_flight_streams: &no_in_flight,
    };
    let out_a0 = finish_catalog_mosaic_layer(1, 1.0, &mosaic, plan_a0, &mut ctx4)
        .expect("synchronized level-0 TemporalDiff must emit");
    let DrawOverlayContent::TemporalDiff(diff_sharp) = out_a0.content else {
        panic!("expected DrawOverlayContent::TemporalDiff");
    };
    for epoch in diff_sharp.epoch_a.iter().chain(diff_sharp.epoch_b.iter()) {
        for band in &epoch.bands {
            assert_eq!(band.pieces[0].warp.patches[0].carrier_level, 0);
        }
    }
}

fn make_diff_mosaic(recipe_id: &str) -> CatalogTemporalMosaic {
    let date_a = UtcDate::new(2025, 6, 15).expect("date a");
    let date_b = UtcDate::new(2025, 7, 15).expect("date b");
    let mut clock = SceneClock::from_utc_date(date_b);
    clock.pin_comparison(SceneEpochComparison::from_dates(date_a, date_b));
    CatalogTemporalMosaic::from_request(
        CatalogMosaicOpenRequest {
            lens: CatalogMosaicLens::analytical(recipe_id),
            qa_mask_enabled: false,
            compare: CatalogMosaicCompareMode::ScalarDiff,
            ..CatalogMosaicOpenRequest::default()
        },
        clock,
    )
}

fn make_prov(id: &str, date: &str, mgrs: &str) -> SceneProvenance {
    SceneProvenance {
        scene_id: id.to_owned(),
        date_label: date.to_owned(),
        acquisition_utc: Some(format!("{date}T10:00:00Z")),
        cloud_cover: Some(0.0),
        mgrs_tile: Some(mgrs.to_owned()),
    }
}

#[test]
fn temporal_diff_multi_tile_different_target_levels_renders_both_tiles() {
    let Some(gpu) = shared_test_gpu_device() else {
        return;
    };

    let mut mosaic = make_diff_mosaic("ndvi");
    let stream_kind = CatalogStreamKind::BandMath("ndvi".to_owned());
    let key_t1_a = CatalogSceneSlotKey {
        item_id: "S2_T1_A".to_owned(),
        stream_kind: stream_kind.clone(),
    };
    let key_t1_b = CatalogSceneSlotKey {
        item_id: "S2_T1_B".to_owned(),
        stream_kind: stream_kind.clone(),
    };
    let key_t2_a = CatalogSceneSlotKey {
        item_id: "S2_T2_A".to_owned(),
        stream_kind: stream_kind.clone(),
    };
    let key_t2_b = CatalogSceneSlotKey {
        item_id: "S2_T2_B".to_owned(),
        stream_kind,
    };

    let mut gpu_cache = GpuTileCache::new(64 * 1024 * 1024);

    // Tile 1 (32TLS) targeted at level 2 (e.g. oblique/farther tile), carrier @ level 2 (delta = 0).
    let t1_a_b0 = make_synthetic_asset("mt-t1-a-nir", 5, 20);
    let t1_a_b1 = make_synthetic_asset("mt-t1-a-red", 5, 21);
    let t1_b_b0 = make_synthetic_asset("mt-t1-b-nir", 5, 22);
    let t1_b_b1 = make_synthetic_asset("mt-t1-b-red", 5, 23);
    for a in [&t1_a_b0, &t1_a_b1, &t1_b_b0, &t1_b_b1] {
        upload_f32_tile(&mut gpu_cache, gpu, a, 2, (0, 0), 0.5);
    }

    // Tile 2 (32TLT) targeted at level 0 (sharp foreground tile), carrier @ level 0 (delta = 0).
    let t2_a_b0 = make_synthetic_asset("mt-t2-a-nir", 5, 24);
    let t2_a_b1 = make_synthetic_asset("mt-t2-a-red", 5, 25);
    let t2_b_b0 = make_synthetic_asset("mt-t2-b-nir", 5, 26);
    let t2_b_b1 = make_synthetic_asset("mt-t2-b-red", 5, 27);
    for a in [&t2_a_b0, &t2_a_b1, &t2_b_b0, &t2_b_b1] {
        upload_f32_tile(&mut gpu_cache, gpu, a, 0, (0, 0), 0.5);
    }

    mosaic.insert_test_ready_scene(
        true,
        key_t1_a.clone(),
        SceneContent::BandSet {
            bands: vec![t1_a_b0, t1_a_b1],
            qa: None,
        },
        make_prov("S2_T1_A", "2025-06-15", "32TLS"),
    );
    mosaic.insert_test_ready_scene(
        false,
        key_t1_b.clone(),
        SceneContent::BandSet {
            bands: vec![t1_b_b0, t1_b_b1],
            qa: None,
        },
        make_prov("S2_T1_B", "2025-07-15", "32TLS"),
    );
    mosaic.insert_test_ready_scene(
        true,
        key_t2_a.clone(),
        SceneContent::BandSet {
            bands: vec![t2_a_b0, t2_a_b1],
            qa: None,
        },
        make_prov("S2_T2_A", "2025-06-15", "32TLT"),
    );
    mosaic.insert_test_ready_scene(
        false,
        key_t2_b.clone(),
        SceneContent::BandSet {
            bands: vec![t2_b_b0, t2_b_b1],
            qa: None,
        },
        make_prov("S2_T2_B", "2025-07-15", "32TLT"),
    );

    let plan_for = |cm: &CatalogTemporalMosaic, key: &CatalogSceneSlotKey, target_level: u8| {
        let SceneContent::BandSet { bands, .. } = &cm.ready_slot(key).expect("slot").content else {
            panic!("expected BandSet");
        };
        PreparedEpochPlan::BandMath {
            bands: bands
                .iter()
                .map(|a| PreparedBandPlan::single(make_plan(a, target_level, vec![(0, 0)])))
                .collect(),
            qa: None,
        }
    };

    let plan = PreparedCatalogMosaicPlan {
        settled: true,
        epoch_a: vec![
            (key_t1_a.clone(), plan_for(&mosaic, &key_t1_a, 2)),
            (key_t2_a.clone(), plan_for(&mosaic, &key_t2_a, 0)),
        ],
        epoch_b: vec![
            (key_t1_b.clone(), plan_for(&mosaic, &key_t1_b, 2)),
            (key_t2_b.clone(), plan_for(&mosaic, &key_t2_b, 0)),
        ],
    };
    let mut carriers = HashSet::new();
    let mut work = Vec::new();
    let no_in_flight = HashSet::new();
    let mut ctx = LayerFrameCtx {
        gpu_cache: &mut gpu_cache,
        carrier_keys: &mut carriers,
        scheduled_work: &mut work,
        auto_streaming_halted: false,
        in_flight_streams: &no_in_flight,
    };

    let out = finish_catalog_mosaic_layer(1, 1.0, &mosaic, plan, &mut ctx)
        .expect("multi-tile TemporalDiff with Tile 1 @ target=2 and Tile 2 @ target=0 must render");
    let DrawOverlayContent::TemporalDiff(diff) = out.content else {
        panic!("expected TemporalDiff");
    };
    assert_eq!(
        diff.epoch_a.len(),
        2,
        "both MGRS tiles must emit in Epoch A"
    );
    assert_eq!(
        diff.epoch_b.len(),
        2,
        "both MGRS tiles must emit in Epoch B"
    );
    assert_eq!(
        diff.epoch_a[0].bands[0].pieces[0].warp.patches[0].carrier_level,
        2
    );
    assert_eq!(
        diff.epoch_a[1].bands[0].pieces[0].warp.patches[0].carrier_level,
        0
    );
    assert_eq!(
        diff.epoch_b[0].bands[0].pieces[0].warp.patches[0].carrier_level,
        2
    );
    assert_eq!(
        diff.epoch_b[1].bands[0].pieces[0].warp.patches[0].carrier_level,
        0
    );
}

#[test]
fn temporal_diff_mixed_gsd_dnbr_syncs_across_10m_and_20m_bands() {
    let Some(gpu) = shared_test_gpu_device() else {
        return;
    };

    // Mixed-GSD dNBR: B08 (10 m, max=5, target=1 -> 20 m/px) + B12 (20 m, max=4, target=0 -> 20 m/px).
    // Raw carrier levels differ by 1 (3 vs 2 at intermediate rung; 1 vs 0 at sharp rung),
    // while coarseness delta (`carrier_level - target_level`) matches cleanly (2 == 2 and 0 == 0)!
    let mut mosaic = make_diff_mosaic("nbr");
    let stream_kind = CatalogStreamKind::BandMath("nbr".to_owned());
    let key_a = CatalogSceneSlotKey {
        item_id: "S2_NBR_A".to_owned(),
        stream_kind: stream_kind.clone(),
    };
    let key_b = CatalogSceneSlotKey {
        item_id: "S2_NBR_B".to_owned(),
        stream_kind,
    };

    let a_b08 = make_synthetic_asset("dnbr-a-b08-10m", 5, 30);
    let a_b12 = make_synthetic_asset("dnbr-a-b12-20m", 4, 31);
    let b_b08 = make_synthetic_asset("dnbr-b-b08-10m", 5, 32);
    let b_b12 = make_synthetic_asset("dnbr-b-b12-20m", 4, 33);

    let mut gpu_cache = GpuTileCache::new(64 * 1024 * 1024);
    // Epoch B has full lean ladders: B08@{5, 3, 1}, B12@{4, 2, 0}.
    for lvl in [5u8, 3, 1] {
        upload_f32_tile(&mut gpu_cache, gpu, &b_b08, lvl, (0, 0), 0.7);
    }
    for lvl in [4u8, 2, 0] {
        upload_f32_tile(&mut gpu_cache, gpu, &b_b12, lvl, (0, 0), 0.2);
    }
    // Epoch A starts at intermediate rung: B08@{5, 3} (delta=2), B12@{4, 2} (delta=2).
    for lvl in [5u8, 3] {
        upload_f32_tile(&mut gpu_cache, gpu, &a_b08, lvl, (0, 0), 0.4);
    }
    for lvl in [4u8, 2] {
        upload_f32_tile(&mut gpu_cache, gpu, &a_b12, lvl, (0, 0), 0.3);
    }

    mosaic.insert_test_ready_scene(
        true,
        key_a.clone(),
        SceneContent::BandSet {
            bands: vec![a_b08, a_b12],
            qa: None,
        },
        make_prov("S2_NBR_A", "2025-06-15", "32TLS"),
    );
    mosaic.insert_test_ready_scene(
        false,
        key_b.clone(),
        SceneContent::BandSet {
            bands: vec![b_b08, b_b12],
            qa: None,
        },
        make_prov("S2_NBR_B", "2025-07-15", "32TLS"),
    );

    let build_dnbr_plan = |cm: &CatalogTemporalMosaic, key: &CatalogSceneSlotKey| {
        let SceneContent::BandSet { bands, .. } = &cm.ready_slot(key).expect("slot").content else {
            panic!("expected BandSet");
        };
        PreparedEpochPlan::BandMath {
            bands: vec![
                PreparedBandPlan::single(make_plan(&bands[0], 1, vec![(0, 0)])),
                PreparedBandPlan::single(make_plan(&bands[1], 0, vec![(0, 0)])),
            ],
            qa: None,
        }
    };

    let no_in_flight = HashSet::new();
    // 1. Intermediate rung: BOTH Epoch A and Epoch B sync to delta=2 (B08@3, B12@2).
    let plan_mid = PreparedCatalogMosaicPlan {
        settled: true,
        epoch_a: vec![(key_a.clone(), build_dnbr_plan(&mosaic, &key_a))],
        epoch_b: vec![(key_b.clone(), build_dnbr_plan(&mosaic, &key_b))],
    };
    let mut carriers = HashSet::new();
    let mut work = Vec::new();
    let mut ctx = LayerFrameCtx {
        gpu_cache: &mut gpu_cache,
        carrier_keys: &mut carriers,
        scheduled_work: &mut work,
        auto_streaming_halted: false,
        in_flight_streams: &no_in_flight,
    };
    let out_mid = finish_catalog_mosaic_layer(1, 1.0, &mosaic, plan_mid, &mut ctx)
        .expect("mixed-GSD dNBR must emit at synchronized delta=2 (B08@3 + B12@2)");
    let DrawOverlayContent::TemporalDiff(diff_mid) = out_mid.content else {
        panic!("expected TemporalDiff");
    };
    for epoch in diff_mid.epoch_a.iter().chain(diff_mid.epoch_b.iter()) {
        assert_eq!(epoch.bands[0].pieces[0].warp.patches[0].carrier_level, 3);
        assert_eq!(epoch.bands[1].pieces[0].warp.patches[0].carrier_level, 2);
    }

    // 2. Sharp snap: upload Epoch A B08@1 + B12@0 -> BOTH epochs snap to delta=0 (B08@1, B12@0).
    let (a_b08_ref, a_b12_ref) = match &mosaic.ready_slot(&key_a).expect("a").content {
        SceneContent::BandSet { bands, .. } => (&bands[0], &bands[1]),
        _ => panic!("expected BandSet"),
    };
    upload_f32_tile(&mut gpu_cache, gpu, a_b08_ref, 1, (0, 0), 0.4);
    upload_f32_tile(&mut gpu_cache, gpu, a_b12_ref, 0, (0, 0), 0.3);

    let plan_sharp = PreparedCatalogMosaicPlan {
        settled: true,
        epoch_a: vec![(key_a.clone(), build_dnbr_plan(&mosaic, &key_a))],
        epoch_b: vec![(key_b.clone(), build_dnbr_plan(&mosaic, &key_b))],
    };
    let mut carriers2 = HashSet::new();
    let mut work2 = Vec::new();
    let mut ctx2 = LayerFrameCtx {
        gpu_cache: &mut gpu_cache,
        carrier_keys: &mut carriers2,
        scheduled_work: &mut work2,
        auto_streaming_halted: false,
        in_flight_streams: &no_in_flight,
    };
    let out_sharp = finish_catalog_mosaic_layer(1, 1.0, &mosaic, plan_sharp, &mut ctx2)
        .expect("mixed-GSD dNBR must snap sharply to B08@1 + B12@0");
    let DrawOverlayContent::TemporalDiff(diff_sharp) = out_sharp.content else {
        panic!("expected TemporalDiff");
    };
    for epoch in diff_sharp.epoch_a.iter().chain(diff_sharp.epoch_b.iter()) {
        assert_eq!(epoch.bands[0].pieces[0].warp.patches[0].carrier_level, 1);
        assert_eq!(epoch.bands[1].pieces[0].warp.patches[0].carrier_level, 0);
    }
}

#[test]
fn temporal_diff_multi_cell_pan_with_apex_edge_cell_still_renders_sharp_interior() {
    let Some(gpu) = shared_test_gpu_device() else {
        return;
    };

    let mut mosaic = make_diff_mosaic("ndvi");
    let stream_kind = CatalogStreamKind::BandMath("ndvi".to_owned());
    let key_a = CatalogSceneSlotKey {
        item_id: "S2_PAN_A".to_owned(),
        stream_kind: stream_kind.clone(),
    };
    let key_b = CatalogSceneSlotKey {
        item_id: "S2_PAN_B".to_owned(),
        stream_kind,
    };

    let a_nir = make_synthetic_asset("pan-a-nir", 5, 40);
    let a_red = make_synthetic_asset("pan-a-red", 5, 41);
    let b_nir = make_synthetic_asset("pan-b-nir", 5, 42);
    let b_red = make_synthetic_asset("pan-b-red", 5, 43);

    let mut gpu_cache = GpuTileCache::new(64 * 1024 * 1024);
    let cells = vec![(0, 0), (1, 0), (2, 0)];
    // All assets have apex level 5 at (0, 0), covering all 3 cells.
    for a in [&a_nir, &a_red, &b_nir, &b_red] {
        upload_f32_tile(&mut gpu_cache, gpu, a, 5, (0, 0), 0.5);
    }
    // Epoch B has sharp level 0 across all 3 cells.
    for &c in &cells {
        upload_f32_tile(&mut gpu_cache, gpu, &b_nir, 0, c, 0.7);
        upload_f32_tile(&mut gpu_cache, gpu, &b_red, 0, c, 0.1);
    }
    // Epoch A has sharp level 0 on interior cells (0, 0) and (1, 0), while newly
    // panned edge cell (2, 0) has ONLY apex level 5 (> basemap_hold_max_carrier_level(0, 5) == 2).
    for &c in &[(0, 0), (1, 0)] {
        upload_f32_tile(&mut gpu_cache, gpu, &a_nir, 0, c, 0.3);
        upload_f32_tile(&mut gpu_cache, gpu, &a_red, 0, c, 0.2);
    }

    mosaic.insert_test_ready_scene(
        true,
        key_a.clone(),
        SceneContent::BandSet {
            bands: vec![a_nir, a_red],
            qa: None,
        },
        make_prov("S2_PAN_A", "2025-06-15", "32TLS"),
    );
    mosaic.insert_test_ready_scene(
        false,
        key_b.clone(),
        SceneContent::BandSet {
            bands: vec![b_nir, b_red],
            qa: None,
        },
        make_prov("S2_PAN_B", "2025-07-15", "32TLS"),
    );

    let build_plan = |cm: &CatalogTemporalMosaic, key: &CatalogSceneSlotKey| {
        let SceneContent::BandSet { bands, .. } = &cm.ready_slot(key).expect("slot").content else {
            panic!("expected BandSet");
        };
        PreparedEpochPlan::BandMath {
            bands: bands
                .iter()
                .map(|a| PreparedBandPlan::single(make_plan(a, 0, cells.clone())))
                .collect(),
            qa: None,
        }
    };

    let plan = PreparedCatalogMosaicPlan {
        settled: true,
        epoch_a: vec![(key_a.clone(), build_plan(&mosaic, &key_a))],
        epoch_b: vec![(key_b.clone(), build_plan(&mosaic, &key_b))],
    };
    let mut carriers = HashSet::new();
    let mut work = Vec::new();
    let no_in_flight = HashSet::new();
    let mut ctx = LayerFrameCtx {
        gpu_cache: &mut gpu_cache,
        carrier_keys: &mut carriers,
        scheduled_work: &mut work,
        auto_streaming_halted: false,
        in_flight_streams: &no_in_flight,
    };

    let out = finish_catalog_mosaic_layer(1, 1.0, &mosaic, plan, &mut ctx)
        .expect("1 apex-only edge cell must NOT blank already-sharp interior TemporalDiff cells");
    let DrawOverlayContent::TemporalDiff(diff) = out.content else {
        panic!("expected TemporalDiff");
    };
    let a_coords: Vec<(u32, u32)> = diff.epoch_a[0].bands[0].pieces[0]
        .warp
        .patches
        .iter()
        .map(|p| (p.mesh_key.x, p.mesh_key.y))
        .collect();
    assert_eq!(
        a_coords,
        vec![(0, 0), (1, 0)],
        "Epoch A must render sharp interior cells (0,0) & (1,0) and withhold only apex edge cell (2,0)"
    );
    assert!(
        diff.epoch_a[0].bands[0].pieces[0]
            .warp
            .patches
            .iter()
            .all(|p| p.carrier_level == 0)
    );
}

#[test]
fn mixed_gsd_per_cell_sync_handles_pan_intermediate_sharp_and_missing_rung_recovery() {
    let Some(gpu) = shared_test_gpu_device() else {
        return;
    };

    // Mixed-GSD NBR: B08 (10 m, max=5, 16384x16384) + B12 (20 m, max=4, 8192x8192) on same Frame.
    // At target_level=0: fine cells (0,0),(1,0) map to coarse (0,0); fine (2,0),(3,0) map to coarse (1,0).
    let b08 = make_synthetic_asset("mgsd-b08-10m", 5, 50);
    let b12 = make_synthetic_asset("mgsd-b12-20m", 4, 51);
    let bands = [b08, b12];
    let style = BandMathStyle::from_recipe_id("nbr", None, false);
    let fine_cells = vec![(0, 0), (1, 0), (2, 0), (3, 0)];
    let coarse_cells = vec![(0, 0), (1, 0)];
    let hold_policy = BandEpochSyncPolicy {
        min_delta: None,
        enforce_basemap_hold: true,
    };
    let no_in_flight = HashSet::new();

    let run = |cache: &mut GpuTileCache| {
        let mut carriers = HashSet::new();
        let mut work = Vec::new();
        let plans = vec![
            PreparedBandPlan::single(make_plan(&bands[0], 0, fine_cells.clone())),
            PreparedBandPlan::single(make_plan(&bands[1], 0, coarse_cells.clone())),
        ];
        let mut ctx = LayerFrameCtx {
            gpu_cache: cache,
            carrier_keys: &mut carriers,
            scheduled_work: &mut work,
            auto_streaming_halted: false,
            in_flight_streams: &no_in_flight,
        };
        let (epoch, ready) = finish_band_epoch_with_policy(
            BandEpochSource::Assets(&bands),
            None,
            &style,
            plans,
            None,
            hold_policy,
            &mut ctx,
        );
        (epoch, ready)
    };

    // 1. Multi-cell pan with 1 coarse (apex-only) edge cell on 10 m band:
    //    B08 has (0,0),(1,0),(2,0) @ level 0, edge cell (3,0) @ apex level 5 ONLY;
    //    B12 has (0,0),(1,0) @ level 0.
    //    Interior cells (0,0),(1,0),(2,0) MUST render sharply; ONLY edge cell (3,0) is withheld!
    let mut pan_cache = GpuTileCache::new(64 * 1024 * 1024);
    upload_f32_tile(&mut pan_cache, gpu, &bands[0], 5, (0, 0), 0.5);
    upload_f32_tile(&mut pan_cache, gpu, &bands[1], 4, (0, 0), 0.3);
    for &c in &[(0, 0), (1, 0), (2, 0)] {
        upload_f32_tile(&mut pan_cache, gpu, &bands[0], 0, c, 0.6);
    }
    for &c in &coarse_cells {
        upload_f32_tile(&mut pan_cache, gpu, &bands[1], 0, c, 0.2);
    }
    let (epoch_pan, ready_pan) = run(&mut pan_cache);
    assert!(
        ready_pan,
        "interior cells must render during multi-cell pan"
    );
    let fine_pan_cells: Vec<(u32, u32, u8)> = epoch_pan.bands[0].pieces[0]
        .warp
        .patches
        .iter()
        .map(|p| (p.mesh_key.x, p.mesh_key.y, p.carrier_level))
        .collect();
    assert_eq!(
        fine_pan_cells,
        vec![(0, 0, 0), (1, 0, 0), (2, 0, 0)],
        "only apex-only fine edge cell (3,0) should be withheld"
    );

    // 1b. Also verify coarse-band apex-only edge cell: B12 (1,0) apex-only level 4 while (0,0) is sharp.
    let mut pan_coarse_cache = GpuTileCache::new(64 * 1024 * 1024);
    upload_f32_tile(&mut pan_coarse_cache, gpu, &bands[0], 5, (0, 0), 0.5);
    upload_f32_tile(&mut pan_coarse_cache, gpu, &bands[1], 4, (0, 0), 0.3);
    for &c in &fine_cells {
        upload_f32_tile(&mut pan_coarse_cache, gpu, &bands[0], 0, c, 0.6);
    }
    upload_f32_tile(&mut pan_coarse_cache, gpu, &bands[1], 0, (0, 0), 0.2);
    let (epoch_pan_c, ready_pan_c) = run(&mut pan_coarse_cache);
    assert!(
        ready_pan_c,
        "interior cells under sharp B12 (0,0) must render while apex-only B12 (1,0) is withheld"
    );
    let fine_pan_c: Vec<(u32, u32)> = epoch_pan_c.bands[0].pieces[0]
        .warp
        .patches
        .iter()
        .map(|p| (p.mesh_key.x, p.mesh_key.y))
        .collect();
    let coarse_pan_c: Vec<(u32, u32)> = epoch_pan_c.bands[1].pieces[0]
        .warp
        .patches
        .iter()
        .map(|p| (p.mesh_key.x, p.mesh_key.y))
        .collect();
    assert_eq!(fine_pan_c, vec![(0, 0), (1, 0)]);
    assert_eq!(coarse_pan_c, vec![(0, 0)]);

    // 2. Intermediate rung sync (level 2) & 3. Sharp snap (level 0):
    let mut prog_cache = GpuTileCache::new(64 * 1024 * 1024);
    upload_f32_tile(&mut prog_cache, gpu, &bands[0], 5, (0, 0), 0.5);
    upload_f32_tile(&mut prog_cache, gpu, &bands[1], 4, (0, 0), 0.3);
    // Apex-only is withheld by basemap hold (5 > 2 and 4 > 2).
    let (_, ready_apex) = run(&mut prog_cache);
    assert!(!ready_apex, "apex-only mixed-GSD must hold behind basemap");

    // Upload B08 level 2 + level 0, and B12 level 2 ONLY: BOTH must sync cleanly at level 2!
    upload_f32_tile(&mut prog_cache, gpu, &bands[0], 2, (0, 0), 0.55);
    upload_f32_tile(&mut prog_cache, gpu, &bands[1], 2, (0, 0), 0.25);
    for &c in &fine_cells {
        upload_f32_tile(&mut prog_cache, gpu, &bands[0], 0, c, 0.6);
    }
    let (epoch_l2, ready_l2) = run(&mut prog_cache);
    assert!(
        ready_l2,
        "mixed-GSD bands must synchronize cleanly at intermediate level 2"
    );
    for (b_idx, band) in epoch_l2.bands.iter().enumerate() {
        assert!(
            band.pieces[0]
                .warp
                .patches
                .iter()
                .all(|p| p.carrier_level == 2),
            "band {b_idx} must clamp to synchronized intermediate level 2"
        );
    }

    // Upload B12 level 0 across both coarse cells: BOTH bands snap synchronously to level 0!
    for &c in &coarse_cells {
        upload_f32_tile(&mut prog_cache, gpu, &bands[1], 0, c, 0.2);
    }
    let (epoch_l0, ready_l0) = run(&mut prog_cache);
    assert!(ready_l0);
    assert_eq!(epoch_l0.bands[0].pieces[0].warp.patches.len(), 4);
    assert_eq!(epoch_l0.bands[1].pieces[0].warp.patches.len(), 2);
    for (b_idx, band) in epoch_l0.bands.iter().enumerate() {
        assert!(
            band.pieces[0]
                .warp
                .patches
                .iter()
                .all(|p| p.carrier_level == 0),
            "band {b_idx} must snap sharply to level 0"
        );
    }

    // 4. Missing intermediate rung recovery:
    //    B08 has {5, 0} across all 4 fine cells (MISSING level 2 everywhere!),
    //    B12 has {4, 0} on interior coarse cell (0,0) and {4, 2} ONLY on edge coarse cell (1,0).
    //    Interior (0,0),(1,0) MUST still render sharply at level 0 while edge (2,0),(3,0) hold;
    //    once B12 (1,0) arrives at level 0, ALL cells recover cleanly to level 0!
    let mut missing_rung_cache = GpuTileCache::new(64 * 1024 * 1024);
    upload_f32_tile(&mut missing_rung_cache, gpu, &bands[0], 5, (0, 0), 0.5);
    upload_f32_tile(&mut missing_rung_cache, gpu, &bands[1], 4, (0, 0), 0.3);
    for &c in &fine_cells {
        upload_f32_tile(&mut missing_rung_cache, gpu, &bands[0], 0, c, 0.6);
    }
    upload_f32_tile(&mut missing_rung_cache, gpu, &bands[1], 0, (0, 0), 0.2);
    upload_f32_tile(&mut missing_rung_cache, gpu, &bands[1], 2, (0, 0), 0.25);

    let (epoch_missing, ready_missing) = run(&mut missing_rung_cache);
    assert!(
        ready_missing,
        "missing intermediate rung on edge cell (1,0) must NOT blank sharp interior cell (0,0)"
    );
    let fine_missing_coords: Vec<(u32, u32)> = epoch_missing.bands[0].pieces[0]
        .warp
        .patches
        .iter()
        .map(|p| (p.mesh_key.x, p.mesh_key.y))
        .collect();
    assert_eq!(fine_missing_coords, vec![(0, 0), (1, 0)]);

    // Recover once B12 (1,0) arrives at level 0 (without ever needing B08 level 2!).
    upload_f32_tile(&mut missing_rung_cache, gpu, &bands[1], 0, (1, 0), 0.2);
    let (epoch_recovered, ready_recovered) = run(&mut missing_rung_cache);
    assert!(ready_recovered);
    assert_eq!(epoch_recovered.bands[0].pieces[0].warp.patches.len(), 4);
    assert_eq!(epoch_recovered.bands[1].pieces[0].warp.patches.len(), 2);
    for band in &epoch_recovered.bands {
        assert!(
            band.pieces[0]
                .warp
                .patches
                .iter()
                .all(|p| p.carrier_level == 0)
        );
    }
}

#[test]
fn heterogeneous_frame_fallback_ignores_apex_edge_cell_and_basemap_hold_lifts_offline() {
    let Some(gpu) = shared_test_gpu_device() else {
        return;
    };

    // Two different Frames (forcing the general heterogeneous-frame fallback path).
    let frame_a = Frame::quad([(47.0, 8.0), (47.0, 9.0), (46.0, 9.0), (46.0, 8.0)]).expect("fa");
    let frame_b = Frame::quad([(47.1, 8.1), (47.1, 9.1), (46.1, 9.1), (46.1, 8.1)]).expect("fb");
    let a = make_synthetic_asset_with_frame("het-a", 5, 60, frame_a);
    let b = make_synthetic_asset_with_frame("het-b", 5, 61, frame_b);
    let bands = [a, b];
    let style = BandMathStyle::from_recipe_id("ndvi", None, false);
    let hold_policy = BandEpochSyncPolicy {
        min_delta: None,
        enforce_basemap_hold: true,
    };

    // 1. Band A has interior (0,0) @ level 0 + apex-only edge cell (1,0) @ level 5;
    //    Band B has (0,0) @ level 0. General fallback must ignore level-5 edge cell
    //    when computing sync_delta so sharp interior (0,0) still renders!
    let mut cache = GpuTileCache::new(64 * 1024 * 1024);
    upload_f32_tile(&mut cache, gpu, &bands[0], 5, (0, 0), 0.5);
    upload_f32_tile(&mut cache, gpu, &bands[0], 0, (0, 0), 0.6);
    upload_f32_tile(&mut cache, gpu, &bands[1], 5, (0, 0), 0.3);
    upload_f32_tile(&mut cache, gpu, &bands[1], 0, (0, 0), 0.2);

    let no_in_flight = HashSet::new();
    let mut carriers = HashSet::new();
    let mut work = Vec::new();
    let mut ctx = LayerFrameCtx {
        gpu_cache: &mut cache,
        carrier_keys: &mut carriers,
        scheduled_work: &mut work,
        auto_streaming_halted: false,
        in_flight_streams: &no_in_flight,
    };
    let (epoch_het, ready_het) = finish_band_epoch_with_policy(
        BandEpochSource::Assets(&bands),
        None,
        &style,
        vec![
            PreparedBandPlan::single(make_plan(&bands[0], 0, vec![(0, 0), (1, 0)])),
            PreparedBandPlan::single(make_plan(&bands[1], 0, vec![(0, 0)])),
        ],
        None,
        hold_policy,
        &mut ctx,
    );
    assert!(
        ready_het,
        "heterogeneous fallback must ignore apex-only edge cells when computing sync_delta"
    );
    assert_eq!(epoch_het.bands[0].pieces[0].warp.patches.len(), 1);
    assert_eq!(
        epoch_het.bands[0].pieces[0].warp.patches[0].carrier_level,
        0
    );

    // 2. Minor #8: Offline / Metered (`auto_streaming_halted = true`) disables
    //    basemap hold once no tile fetches are in flight so cached apex tiles render,
    //    while keeping basemap hold active as long as a stream is still in flight.
    let mut apex_cache = GpuTileCache::new(64 * 1024 * 1024);
    upload_f32_tile(&mut apex_cache, gpu, &bands[0], 5, (0, 0), 0.5);
    upload_f32_tile(&mut apex_cache, gpu, &bands[1], 5, (0, 0), 0.3);

    let mut active_in_flight: HashSet<StreamKey> = HashSet::new();
    active_in_flight.insert(bands[0].meta().stream_key());

    let run_offline = |cache: &mut GpuTileCache, halted: bool, in_flight: &HashSet<StreamKey>| {
        let mut c = HashSet::new();
        let mut w = Vec::new();
        let mut lctx = LayerFrameCtx {
            gpu_cache: cache,
            carrier_keys: &mut c,
            scheduled_work: &mut w,
            auto_streaming_halted: halted,
            in_flight_streams: in_flight,
        };
        finish_band_epoch_with_policy(
            BandEpochSource::Assets(&bands),
            None,
            &style,
            vec![
                PreparedBandPlan::single(make_plan(&bands[0], 0, vec![(0, 0)])),
                PreparedBandPlan::single(make_plan(&bands[1], 0, vec![(0, 0)])),
            ],
            None,
            hold_policy,
            &mut lctx,
        )
    };

    assert!(
        !run_offline(&mut apex_cache, false, &no_in_flight).1,
        "online basemap hold must withhold apex level 5"
    );
    assert!(
        !run_offline(&mut apex_cache, true, &active_in_flight).1,
        "halted mode with in-flight local decode must keep basemap hold active"
    );
    let (epoch_off, ready_off) = run_offline(&mut apex_cache, true, &no_in_flight);
    assert!(
        ready_off,
        "halted offline/metered mode with zero in-flight fetches must lift basemap hold and render cached coarse tiles"
    );
    assert_eq!(
        epoch_off.bands[0].pieces[0].warp.patches[0].carrier_level,
        5
    );
    assert_eq!(
        epoch_off.bands[1].pieces[0].warp.patches[0].carrier_level,
        5
    );
}

#[test]
fn prepare_catalog_mosaic_enforces_aggregate_vram_cap_across_9_ready_tiles() {
    let mut mosaic = CatalogTemporalMosaic::from_request(
        CatalogMosaicOpenRequest {
            lens: CatalogMosaicLens::analytical("ndvi"),
            qa_mask_enabled: false,
            ..CatalogMosaicOpenRequest::default()
        },
        SceneClock::from_utc_date(UtcDate::new(2025, 7, 15).expect("date")),
    );
    let stream_kind = CatalogStreamKind::BandMath("ndvi".to_owned());

    // Place 9 ready MGRS scenes inside a 3x3 grid around (46.5, 8.5) on a 64 MiB cache.
    let mut keys = Vec::new();
    let mut relaid = 100u64;
    for row in 0..3 {
        for col in 0..3 {
            let lat_n = 47.0 - f64::from(row) * 0.3;
            let lat_s = lat_n - 0.3;
            let lon_w = 8.0 + f64::from(col) * 0.3;
            let lon_e = lon_w + 0.3;
            let frame = Frame::quad([
                (lat_n, lon_w),
                (lat_n, lon_e),
                (lat_s, lon_e),
                (lat_s, lon_w),
            ])
            .expect("tile frame");
            let tile_name = format!("32TL{}", (b'A' + (row * 3 + col) as u8) as char);
            let key = CatalogSceneSlotKey {
                item_id: format!("S2_{tile_name}"),
                stream_kind: stream_kind.clone(),
            };
            let b0 = make_synthetic_asset_with_frame(
                &format!("vram-{tile_name}-b0"),
                5,
                relaid,
                frame.clone(),
            );
            relaid += 1;
            let b1 =
                make_synthetic_asset_with_frame(&format!("vram-{tile_name}-b1"), 5, relaid, frame);
            relaid += 1;
            mosaic.insert_test_ready_scene(
                false,
                key.clone(),
                SceneContent::BandSet {
                    bands: vec![b0, b1],
                    qa: None,
                },
                make_prov(&format!("S2_{tile_name}"), "2025-07-15", &tile_name),
            );
            keys.push(key);
        }
    }

    let gpu_cache = GpuTileCache::new(64 * 1024 * 1024);
    let width_px = 1280u32;
    let height_px = 720u32;
    let camera = Camera::at(46.55, 8.45, 45_000.0);
    let frustum = camera.frustum(f64::from(width_px) / f64::from(height_px));
    let viewport_mpp = camera.metres_per_pixel(f64::from(height_px));
    let weight = mosaic.logical_appetite_weight_bytes();
    let total_weight = weight.saturating_mul(2); // Simulate basemap + mosaic sharing 64 MiB floor.
    let appetite_bytes = gpu_cache.proportional_pyramid_byte_cap(weight, total_weight);

    let prep_ctx = PrepareFrameCtx {
        camera: &camera,
        width_px,
        height_px,
        frustum: &frustum,
        viewport_mpp,
        gpu_cache: &gpu_cache,
        total_appetite_weight: total_weight,
    };

    let (plans_b, plans_a) = prepare_ready_slots_within_budget(&mut mosaic, &keys, &[], &prep_ctx);
    assert!(plans_a.is_empty());
    assert_eq!(plans_b.len(), 9);

    let mut total_bytes = 0usize;
    for (key, plan) in &plans_b {
        let slot = mosaic.ready_slot(key).expect("slot");
        let (SceneContent::BandSet { bands, .. }, PreparedEpochPlan::BandMath { bands: bp, .. }) =
            (&slot.content, plan)
        else {
            panic!("expected BandSet");
        };
        for (asset, band_plan) in bands.iter().zip(bp) {
            let cells: usize = band_plan
                .pieces
                .iter()
                .map(|(_, p)| p.target_cells.len())
                .sum();
            total_bytes = total_bytes.saturating_add(cells * asset.observed_tile_bytes());
        }
    }
    assert!(
        total_bytes <= appetite_bytes,
        "aggregate visible bytes across 9 ready MGRS tiles ({total_bytes} B) must fit inside appetite_bytes ({appetite_bytes} B)"
    );
}

fn make_cross_fade_mosaic(lens: CatalogMosaicLens, blend_t: f32) -> CatalogTemporalMosaic {
    let date_a = UtcDate::new(2025, 6, 15).expect("date a");
    let date_b = UtcDate::new(2025, 7, 15).expect("date b");
    let mut clock = SceneClock::from_utc_date(date_b);
    clock.pin_comparison(SceneEpochComparison::from_dates(date_a, date_b));
    CatalogTemporalMosaic::from_request(
        CatalogMosaicOpenRequest {
            lens,
            qa_mask_enabled: false,
            compare: CatalogMosaicCompareMode::CrossFade { blend_t },
            ..CatalogMosaicOpenRequest::default()
        },
        clock,
    )
}

fn make_synthetic_asset_with_format(
    key: &str,
    max_level: u8,
    relaid: u64,
    format: PixelFormat,
) -> RasterAsset {
    let width = 512u32 << max_level;
    let height = 512u32 << max_level;
    let source = SyntheticPyramidSource::new(key, width, height, max_level);
    let spec = TileStreamSpec {
        band: BandKey::Index(0),
        format,
        gutter: 0,
        decode_rev: 0,
    };
    let meta = source.pyramid_meta(spec).expect("meta");
    let frame = Frame::quad([(47.0, 8.0), (47.0, 9.0), (46.0, 9.0), (46.0, 8.0)]).expect("frame");
    let geo = GeoBinding::new(frame, width, height, max_level, None, relaid);
    RasterAsset::new(
        key.to_owned(),
        LayerOrigin::Local {
            path: PathBuf::from(format!("{key}.tif")),
        },
        source,
        geo,
        meta,
    )
}

fn upload_rgba_tile(
    gpu_cache: &mut GpuTileCache,
    gpu: &(wgpu::Device, wgpu::Queue),
    asset: &RasterAsset,
    level: u8,
    cell: (u32, u32),
    rgba: [u8; 4],
) -> TileKey {
    let (device, queue) = gpu;
    let key = asset.meta().tile_key(level, cell.0, cell.1);
    let mut bytes = Vec::with_capacity(4 * 4 * 4);
    for _ in 0..16 {
        bytes.extend_from_slice(&rgba);
    }
    let decoded =
        DecodedTile::try_new(4, 4, PixelFormat::Rgba8UnormSrgb, bytes).expect("decoded rgba");
    gpu_cache
        .upload_and_insert(device, queue, key, &decoded)
        .expect("upload rgba tile");
    key
}

fn upload_r8u_tile(
    gpu_cache: &mut GpuTileCache,
    gpu: &(wgpu::Device, wgpu::Queue),
    asset: &RasterAsset,
    level: u8,
    cell: (u32, u32),
    val: u8,
) -> TileKey {
    let (device, queue) = gpu;
    let key = asset.meta().tile_key(level, cell.0, cell.1);
    let bytes = vec![val; 16];
    let decoded = DecodedTile::try_new(4, 4, PixelFormat::R8Uint, bytes).expect("decoded r8u");
    gpu_cache
        .upload_and_insert(device, queue, key, &decoded)
        .expect("upload r8u tile");
    key
}

#[test]
fn catalog_mosaic_cross_fade_holds_epoch_b_while_a_loads_and_syncs_per_tile_deltas() {
    let Some(gpu) = shared_test_gpu_device() else {
        return;
    };

    use crate::render::DrawTemporalCrossFadeSource;

    let mut mosaic = make_cross_fade_mosaic(CatalogMosaicLens::analytical("ndvi"), 0.5);
    let stream_kind = CatalogStreamKind::BandMath("ndvi".to_owned());
    let key_t1_a = CatalogSceneSlotKey {
        item_id: "S2_CF_T1_A".to_owned(),
        stream_kind: stream_kind.clone(),
    };
    let key_t1_b = CatalogSceneSlotKey {
        item_id: "S2_CF_T1_B".to_owned(),
        stream_kind: stream_kind.clone(),
    };
    let key_t2_a = CatalogSceneSlotKey {
        item_id: "S2_CF_T2_A".to_owned(),
        stream_kind: stream_kind.clone(),
    };
    let key_t2_b = CatalogSceneSlotKey {
        item_id: "S2_CF_T2_B".to_owned(),
        stream_kind,
    };

    let mut gpu_cache = GpuTileCache::new(64 * 1024 * 1024);

    // Tile 1 (32TLS): Epoch B has full lean ladder {5, 2, 0}; Epoch A starts empty (loading).
    let t1_a_nir = make_synthetic_asset("cf-t1-a-nir", 5, 200);
    let t1_a_red = make_synthetic_asset("cf-t1-a-red", 5, 201);
    let t1_b_nir = make_synthetic_asset("cf-t1-b-nir", 5, 202);
    let t1_b_red = make_synthetic_asset("cf-t1-b-red", 5, 203);
    for lvl in [5u8, 2, 0] {
        upload_f32_tile(&mut gpu_cache, gpu, &t1_b_nir, lvl, (0, 0), 0.7);
        upload_f32_tile(&mut gpu_cache, gpu, &t1_b_red, lvl, (0, 0), 0.1);
    }

    // Tile 2 (32TLT): Epoch B is sharp @ level 0; Epoch A has NO uploaded tiles yet.
    let t2_a_nir = make_synthetic_asset("cf-t2-a-nir", 5, 204);
    let t2_a_red = make_synthetic_asset("cf-t2-a-red", 5, 205);
    let t2_b_nir = make_synthetic_asset("cf-t2-b-nir", 5, 206);
    let t2_b_red = make_synthetic_asset("cf-t2-b-red", 5, 207);
    upload_f32_tile(&mut gpu_cache, gpu, &t2_b_nir, 0, (0, 0), 0.65);
    upload_f32_tile(&mut gpu_cache, gpu, &t2_b_red, 0, (0, 0), 0.15);

    mosaic.insert_test_ready_scene(
        true,
        key_t1_a.clone(),
        SceneContent::BandSet {
            bands: vec![t1_a_nir, t1_a_red],
            qa: None,
        },
        make_prov("S2_CF_T1_A", "2025-06-15", "32TLS"),
    );
    mosaic.insert_test_ready_scene(
        false,
        key_t1_b.clone(),
        SceneContent::BandSet {
            bands: vec![t1_b_nir, t1_b_red],
            qa: None,
        },
        make_prov("S2_CF_T1_B", "2025-07-15", "32TLS"),
    );
    mosaic.insert_test_ready_scene(
        true,
        key_t2_a.clone(),
        SceneContent::BandSet {
            bands: vec![t2_a_nir, t2_a_red],
            qa: None,
        },
        make_prov("S2_CF_T2_A", "2025-06-15", "32TLT"),
    );
    mosaic.insert_test_ready_scene(
        false,
        key_t2_b.clone(),
        SceneContent::BandSet {
            bands: vec![t2_b_nir, t2_b_red],
            qa: None,
        },
        make_prov("S2_CF_T2_B", "2025-07-15", "32TLT"),
    );

    let build_plan = |cm: &CatalogTemporalMosaic, key: &CatalogSceneSlotKey| {
        let SceneContent::BandSet { bands, .. } = &cm.ready_slot(key).expect("slot").content else {
            panic!("expected BandSet");
        };
        PreparedEpochPlan::BandMath {
            bands: bands
                .iter()
                .map(|a| PreparedBandPlan::single(make_plan(a, 0, vec![(0, 0)])))
                .collect(),
            qa: None,
        }
    };

    let no_in_flight = HashSet::new();

    // 1. While Epoch A has NO ready tiles, CrossFade MUST fall back cleanly to single-epoch
    //    BandMath Epoch B (NO blank or 50%-ghost TemporalCrossFade!).
    let plan_loading = PreparedCatalogMosaicPlan {
        settled: true,
        epoch_a: vec![
            (key_t1_a.clone(), build_plan(&mosaic, &key_t1_a)),
            (key_t2_a.clone(), build_plan(&mosaic, &key_t2_a)),
        ],
        epoch_b: vec![
            (key_t1_b.clone(), build_plan(&mosaic, &key_t1_b)),
            (key_t2_b.clone(), build_plan(&mosaic, &key_t2_b)),
        ],
    };
    let mut carriers = HashSet::new();
    let mut work = Vec::new();
    let mut ctx = LayerFrameCtx {
        gpu_cache: &mut gpu_cache,
        carrier_keys: &mut carriers,
        scheduled_work: &mut work,
        auto_streaming_halted: false,
        in_flight_streams: &no_in_flight,
    };
    let out_loading = finish_catalog_mosaic_layer(1, 1.0, &mosaic, plan_loading, &mut ctx)
        .expect("CrossFade must hold opaque Epoch B while Epoch A is loading");
    assert!(
        matches!(out_loading.content, DrawOverlayContent::BandMath(_)),
        "CrossFade with empty Epoch A must emit single-epoch BandMath (zero 50%-ghost flash)"
    );

    // 2. Upload level 2 for Tile 1 Epoch A (Tile 2 Epoch A still loading!):
    //    - Tile 1 syncs BOTH Epoch A and Epoch B to carrier_level == 2 (shared_deltas),
    //    - Tile 2 (not ready in Epoch A) mirrors sharp level-0 Epoch B into Epoch A
    //      so Tile 2 renders 100% opaque Epoch B instead of a 50%-transparent ghost!
    let (t1_a_nir_ref, t1_a_red_ref) = match &mosaic.ready_slot(&key_t1_a).expect("t1_a").content {
        SceneContent::BandSet { bands, .. } => (&bands[0], &bands[1]),
        _ => panic!("expected BandSet"),
    };
    upload_f32_tile(&mut gpu_cache, gpu, t1_a_nir_ref, 2, (0, 0), 0.3);
    upload_f32_tile(&mut gpu_cache, gpu, t1_a_red_ref, 2, (0, 0), 0.2);

    let plan_synced = PreparedCatalogMosaicPlan {
        settled: true,
        epoch_a: vec![
            (key_t1_a.clone(), build_plan(&mosaic, &key_t1_a)),
            (key_t2_a.clone(), build_plan(&mosaic, &key_t2_a)),
        ],
        epoch_b: vec![
            (key_t1_b.clone(), build_plan(&mosaic, &key_t1_b)),
            (key_t2_b.clone(), build_plan(&mosaic, &key_t2_b)),
        ],
    };
    let mut carriers2 = HashSet::new();
    let mut work2 = Vec::new();
    let mut ctx2 = LayerFrameCtx {
        gpu_cache: &mut gpu_cache,
        carrier_keys: &mut carriers2,
        scheduled_work: &mut work2,
        auto_streaming_halted: false,
        in_flight_streams: &no_in_flight,
    };
    let out_synced = finish_catalog_mosaic_layer(1, 1.0, &mosaic, plan_synced, &mut ctx2)
        .expect("CrossFade with Tile 1 synced must emit TemporalCrossFade");
    let DrawOverlayContent::TemporalCrossFade(cf) = out_synced.content else {
        panic!("expected TemporalCrossFade once Tile 1 is synced");
    };
    let DrawTemporalCrossFadeSource::BandMathScalar {
        epoch_a, epoch_b, ..
    } = cf.source
    else {
        panic!("expected BandMathScalar CrossFade");
    };
    assert_eq!(epoch_a.len(), 2);
    assert_eq!(epoch_b.len(), 2);
    // Tile 1 clamped to synchronized carrier_level 2 in BOTH Epoch A and Epoch B!
    assert_eq!(
        epoch_a[0].bands[0].pieces[0].warp.patches[0].carrier_level,
        2
    );
    assert_eq!(
        epoch_b[0].bands[0].pieces[0].warp.patches[0].carrier_level,
        2
    );
    // Tile 2 mirrors sharp level-0 Epoch B into Epoch A (same source key & level 0).
    assert_eq!(
        epoch_a[1].bands[0].pieces[0].warp.patches[0].carrier_level,
        0
    );
    assert_eq!(
        epoch_b[1].bands[0].pieces[0].warp.patches[0].carrier_level,
        0
    );
    assert_eq!(
        epoch_a[1].bands[0].pieces[0].warp.patches[0]
            .mesh_key
            .source,
        epoch_b[1].bands[0].pieces[0].warp.patches[0]
            .mesh_key
            .source,
        "unready Tile 2 in Epoch A must fall back to Epoch B cleanly"
    );

    // 3. DirectDisplay (Visual) CrossFade also holds Epoch B when Epoch A is loading
    //    and transitions to TemporalCrossFade(DirectDisplay) once both have tiles.
    let mut vis_mosaic = make_cross_fade_mosaic(CatalogMosaicLens::TrueColor, 0.5);
    let vis_kind = CatalogStreamKind::Visual;
    let vk_a = CatalogSceneSlotKey {
        item_id: "S2_VIS_A".to_owned(),
        stream_kind: vis_kind.clone(),
    };
    let vk_b = CatalogSceneSlotKey {
        item_id: "S2_VIS_B".to_owned(),
        stream_kind: vis_kind,
    };
    let vis_a = make_synthetic_asset_with_format("cf-vis-a", 4, 210, PixelFormat::Rgba8UnormSrgb);
    let vis_b = make_synthetic_asset_with_format("cf-vis-b", 4, 211, PixelFormat::Rgba8UnormSrgb);
    upload_rgba_tile(&mut gpu_cache, gpu, &vis_b, 0, (0, 0), [40, 120, 60, 255]);
    vis_mosaic.insert_test_ready_scene(
        true,
        vk_a.clone(),
        SceneContent::Single(Box::new(vis_a)),
        make_prov("S2_VIS_A", "2025-06-15", "32TLS"),
    );
    vis_mosaic.insert_test_ready_scene(
        false,
        vk_b.clone(),
        SceneContent::Single(Box::new(vis_b)),
        make_prov("S2_VIS_B", "2025-07-15", "32TLS"),
    );
    let build_vis_plan = |cm: &CatalogTemporalMosaic, key: &CatalogSceneSlotKey| {
        let SceneContent::Single(asset) = &cm.ready_slot(key).expect("slot").content else {
            panic!("expected Single");
        };
        PreparedEpochPlan::Single(make_plan(asset, 0, vec![(0, 0)]))
    };
    let vplan1 = PreparedCatalogMosaicPlan {
        settled: true,
        epoch_a: vec![(vk_a.clone(), build_vis_plan(&vis_mosaic, &vk_a))],
        epoch_b: vec![(vk_b.clone(), build_vis_plan(&vis_mosaic, &vk_b))],
    };
    let mut vc1 = HashSet::new();
    let mut vw1 = Vec::new();
    let mut vctx1 = LayerFrameCtx {
        gpu_cache: &mut gpu_cache,
        carrier_keys: &mut vc1,
        scheduled_work: &mut vw1,
        auto_streaming_halted: false,
        in_flight_streams: &no_in_flight,
    };
    let vout1 = finish_catalog_mosaic_layer(2, 1.0, &vis_mosaic, vplan1, &mut vctx1)
        .expect("Visual CrossFade must hold Epoch B while Epoch A is loading");
    assert!(
        matches!(vout1.content, DrawOverlayContent::Direct { .. }),
        "Visual CrossFade with empty Epoch A must emit Direct single-epoch Epoch B"
    );

    let SceneContent::Single(vis_a_ref) = &vis_mosaic.ready_slot(&vk_a).expect("va").content else {
        panic!("expected Single");
    };
    upload_rgba_tile(
        &mut gpu_cache,
        gpu,
        vis_a_ref,
        0,
        (0, 0),
        [120, 90, 40, 255],
    );
    let vplan2 = PreparedCatalogMosaicPlan {
        settled: true,
        epoch_a: vec![(vk_a.clone(), build_vis_plan(&vis_mosaic, &vk_a))],
        epoch_b: vec![(vk_b.clone(), build_vis_plan(&vis_mosaic, &vk_b))],
    };
    let mut vc2 = HashSet::new();
    let mut vw2 = Vec::new();
    let mut vctx2 = LayerFrameCtx {
        gpu_cache: &mut gpu_cache,
        carrier_keys: &mut vc2,
        scheduled_work: &mut vw2,
        auto_streaming_halted: false,
        in_flight_streams: &no_in_flight,
    };
    let vout2 = finish_catalog_mosaic_layer(2, 1.0, &vis_mosaic, vplan2, &mut vctx2)
        .expect("Visual CrossFade with both epochs ready must emit TemporalCrossFade");
    assert!(matches!(
        vout2.content,
        DrawOverlayContent::TemporalCrossFade(_)
    ));
}

#[test]
fn timeline_cross_fade_holds_single_ready_epoch_until_qa_mask_is_ready() {
    let Some(gpu) = shared_test_gpu_device() else {
        return;
    };

    use super::timeline::{TimelineDrawPair, finish_timeline_cross_fade};

    let style = BandMathStyle::from_recipe_id("ndvi", None, true);
    assert!(style.qa_mask_enabled());

    let a_nir = make_synthetic_asset("tl-cf-a-nir", 2, 220);
    let a_red = make_synthetic_asset("tl-cf-a-red", 2, 221);
    let a_qa = make_synthetic_asset_with_format("tl-cf-a-qa", 2, 222, PixelFormat::R8Uint);
    let b_nir = make_synthetic_asset("tl-cf-b-nir", 2, 223);
    let b_red = make_synthetic_asset("tl-cf-b-red", 2, 224);
    let b_qa = make_synthetic_asset_with_format("tl-cf-b-qa", 2, 225, PixelFormat::R8Uint);

    let mut gpu_cache = GpuTileCache::new(64 * 1024 * 1024);
    // Epoch A has optical bands ready, but QA mask is NOT uploaded yet (`!ready_a`).
    upload_f32_tile(&mut gpu_cache, gpu, &a_nir, 0, (0, 0), 0.4);
    upload_f32_tile(&mut gpu_cache, gpu, &a_red, 0, (0, 0), 0.2);
    // Epoch B has BOTH optical bands AND QA mask uploaded (`ready_b`).
    upload_f32_tile(&mut gpu_cache, gpu, &b_nir, 0, (0, 0), 0.7);
    upload_f32_tile(&mut gpu_cache, gpu, &b_red, 0, (0, 0), 0.1);
    upload_r8u_tile(&mut gpu_cache, gpu, &b_qa, 0, (0, 0), 4);

    let ref_content = SceneContent::BandSet {
        bands: vec![a_nir, a_red],
        qa: Some(Box::new(a_qa)),
    };
    let active_content = SceneContent::BandSet {
        bands: vec![b_nir, b_red],
        qa: Some(Box::new(b_qa)),
    };
    let make_band_plan = |content: &SceneContent| {
        let SceneContent::BandSet { bands, qa } = content else {
            panic!("expected BandSet");
        };
        PreparedEpochPlan::BandMath {
            bands: bands
                .iter()
                .map(|a| PreparedBandPlan::single(make_plan(a, 0, vec![(0, 0)])))
                .collect(),
            qa: qa.as_deref().map(|q| make_plan(q, 0, vec![(0, 0)])),
        }
    };

    let no_in_flight = HashSet::new();
    let mut c1 = HashSet::new();
    let mut w1 = Vec::new();
    let mut ctx1 = LayerFrameCtx {
        gpu_cache: &mut gpu_cache,
        carrier_keys: &mut c1,
        scheduled_work: &mut w1,
        auto_streaming_halted: false,
        in_flight_streams: &no_in_flight,
    };
    let out1 = finish_timeline_cross_fade(
        TimelineDrawPair {
            layer_id: 7,
            opacity: 1.0,
            single_style: None,
            bm_style: Some(&style),
            ref_content: &ref_content,
            ref_plan: make_band_plan(&ref_content),
            active_content: &active_content,
            active_plan: make_band_plan(&active_content),
        },
        0.5,
        &mut ctx1,
    )
    .expect("must fall back cleanly to ready Epoch B");
    assert!(
        matches!(out1.content, DrawOverlayContent::BandMath(_)),
        "Timeline CrossFade must NEVER emit unready Epoch A (missing QA tile); must fall back to single-epoch BandMath"
    );

    // Once Epoch A's QA mask arrives (`ready_a && ready_b`), emits TemporalCrossFade cleanly.
    let SceneContent::BandSet { qa: Some(qa_a), .. } = &ref_content else {
        panic!("expected qa");
    };
    upload_r8u_tile(&mut gpu_cache, gpu, qa_a, 0, (0, 0), 4);
    let mut c2 = HashSet::new();
    let mut w2 = Vec::new();
    let mut ctx2 = LayerFrameCtx {
        gpu_cache: &mut gpu_cache,
        carrier_keys: &mut c2,
        scheduled_work: &mut w2,
        auto_streaming_halted: false,
        in_flight_streams: &no_in_flight,
    };
    let out2 = finish_timeline_cross_fade(
        TimelineDrawPair {
            layer_id: 7,
            opacity: 1.0,
            single_style: None,
            bm_style: Some(&style),
            ref_content: &ref_content,
            ref_plan: make_band_plan(&ref_content),
            active_content: &active_content,
            active_plan: make_band_plan(&active_content),
        },
        0.5,
        &mut ctx2,
    )
    .expect("must emit TemporalCrossFade once both epochs and QA masks are ready");
    assert!(matches!(
        out2.content,
        DrawOverlayContent::TemporalCrossFade(_)
    ));
}
