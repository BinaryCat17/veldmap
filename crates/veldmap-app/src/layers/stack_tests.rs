use std::path::{Path, PathBuf};
use std::sync::Arc;

use veldmap_core::geo::{Frame, Projection};
use veldmap_core::sync::{CancelToken, lock_unpoisoned};
use veldmap_core::tile::{SourceFingerprint, SourceId};
use veldmap_raster::{
    DecodeContext, LevelPlan, RasterDescription, RasterError, RasterSource, ServeMode, TileEmit,
};

use super::*;
use crate::layers::{CrsOverride, LayerInitOptions};

struct StubSource {
    fp: SourceFingerprint,
    src: SourceId,
    desc: RasterDescription,
}

impl StubSource {
    fn arc(tag: u8, width: u32, height: u32) -> Arc<dyn RasterSource> {
        let fp = SourceFingerprint::from_digest([tag; 32]);
        let src = SourceId::from_stable_key(&format!("stub-{tag}"));
        let desc = RasterDescription {
            width,
            height,
            bands: Vec::new(),
            ties: Vec::new(),
            placement: None,
            geographic_crs: None,
            vertical_datum: None,
            vertical_units: None,
            vertical_units_explicit: false,
            binding_trouble: None,
            levels: vec![LevelPlan {
                serve: ServeMode::Pointwise,
                estimated_peak_bytes: 1024,
                fits: true,
            }],
        };
        Arc::new(Self { fp, src, desc })
    }
}

impl RasterSource for StubSource {
    fn fingerprint(&self) -> SourceFingerprint {
        self.fp
    }

    fn source_id(&self) -> SourceId {
        self.src
    }

    fn description(&self) -> &RasterDescription {
        &self.desc
    }

    fn pyramid_meta(
        &self,
        spec: veldmap_core::tile::TileStreamSpec,
    ) -> Result<veldmap_raster::PyramidMeta, RasterError> {
        Ok(veldmap_raster::PyramidMeta {
            source: self.src,
            spec,
            levels: self.desc.levels.clone(),
        })
    }

    fn pass_peak_bytes(&self, _spec: veldmap_core::tile::TileStreamSpec) -> u64 {
        1024
    }

    fn produce_pass(
        &self,
        _spec: veldmap_core::tile::TileStreamSpec,
        _ctx: &DecodeContext<'_>,
        _emit: TileEmit<'_>,
    ) -> Result<(), RasterError> {
        Ok(())
    }

    fn sample_band(
        &self,
        _spec: veldmap_core::tile::TileStreamSpec,
        _px: u32,
        _py: u32,
        _ctx: &DecodeContext<'_>,
    ) -> Result<veldmap_raster::BandSample, RasterError> {
        Ok(veldmap_raster::BandSample::Unavailable)
    }
}

fn utm_frame(pixel_size_m: f64) -> Frame {
    let proj = Projection::from_epsg(32637).expect("UTM 37N");
    Frame::from_pixel_affine(
        proj,
        [
            pixel_size_m,
            0.0,
            500_000.0,
            0.0,
            -pixel_size_m,
            5_200_000.0,
        ],
        512,
        512,
    )
    .expect("valid UTM frame")
}

fn make_layer(id: u64, tag: u8, pixel_size_m: f64) -> OverlayLayer {
    OverlayLayer::from_source(
        LayerId(id),
        PathBuf::from(format!("/tmp/layer_{id}.tif")),
        StubSource::arc(tag, 512, 512),
        utm_frame(pixel_size_m),
        LayerInitOptions {
            visible: true,
            opacity: 1.0,
            crs_override: None,
            style: None,
            local_lens: None,
        },
        id,
    )
}

#[test]
fn layer_stack_reorder_visibility_opacity_and_reload_transitions() {
    let mut stack = LayerStack::default();
    stack.push(make_layer(1, 1, 10.0));
    stack.push(make_layer(2, 2, 2.0));
    stack.push(make_layer(3, 1, 5.0)); // shares source tag=1 with layer 1

    // Reorder respects painter's order bounds (0 = bottom, len-1 = top).
    assert!(!stack.move_down(LayerId(1)));
    assert!(!stack.move_up(LayerId(3)));
    assert!(stack.move_up(LayerId(1)));
    let ids: Vec<LayerId> = stack.layers().iter().map(OverlayLayer::id).collect();
    assert_eq!(ids, vec![LayerId(2), LayerId(1), LayerId(3)]);
    assert!(stack.move_down(LayerId(1)));
    let ids: Vec<LayerId> = stack.layers().iter().map(OverlayLayer::id).collect();
    assert_eq!(ids, vec![LayerId(1), LayerId(2), LayerId(3)]);

    // Shared-source queries and topmost active pixel size.
    let shared_src = stack
        .get(LayerId(1))
        .expect("layer 1")
        .single_asset()
        .expect("single")
        .source_id();
    assert_eq!(stack.count_sharing_source(shared_src), 2);
    assert!(stack.has_visible_source(shared_src));
    let top_px = stack
        .topmost_visible_source_pixel_size_m()
        .expect("topmost pixel size");
    assert!((top_px.0 - 5.0).abs() < 0.1);

    // Visibility transition clears both `wanted` and `wanted_shared`.
    let l3 = stack.get_mut(LayerId(3)).expect("layer 3");
    let tk = l3.single_asset().expect("single").meta().tile_key(0, 0, 0);
    l3.replace_wanted([tk]);
    assert_eq!(l3.wanted().len(), 1);
    assert_eq!(lock_unpoisoned(&l3.wanted_shared()).len(), 1);
    assert!(!l3.set_visible(true));
    assert!(l3.set_visible(false));
    assert!(l3.wanted().is_empty());
    assert!(lock_unpoisoned(&l3.wanted_shared()).is_empty());

    // Opacity clamping & NaN guard.
    assert!(l3.set_opacity(-0.5));
    assert_eq!(l3.opacity(), 0.0);
    assert!(!l3.set_opacity(0.0));
    assert!(l3.set_opacity(f32::NAN));
    assert_eq!(l3.opacity(), 1.0);
    assert!(l3.set_visible(true));

    // Reload lifecycle: begin_reload -> fail_reload -> begin_reload -> replace_reloaded.
    let l1 = stack.get_mut(LayerId(1)).expect("layer 1");
    let l1_tk = l1.single_asset().expect("single").meta().tile_key(0, 0, 0);
    l1.replace_wanted([l1_tk]);
    let prep1 = l1.begin_reload(CancelToken::new()).expect("reload prep");
    assert!(prep1.old_cancel.is_none());
    assert_eq!(prep1.old_source, shared_src);
    assert!(l1.is_reloading());
    assert!(!l1.is_active());
    assert!(l1.wanted().is_empty());
    assert!(l1.matches_reload_seq(prep1.reload_seq));

    l1.fail_reload("disk read failed".to_owned());
    assert!(!l1.is_reloading());
    assert!(l1.is_active());
    assert_eq!(
        l1.to_summary(0, false, true, false).last_error.as_deref(),
        Some("disk read failed")
    );

    let prep2 = l1.begin_reload(CancelToken::new()).expect("reload prep 2");
    assert!(prep2.reload_seq > prep1.reload_seq);
    assert!(!l1.matches_reload_seq(prep1.reload_seq));
    assert!(l1.matches_reload_seq(prep2.reload_seq));

    let new_src = StubSource::arc(9, 512, 512);
    let new_src_id = new_src.source_id();
    let old_src = l1
        .replace_reloaded(
            PathBuf::from("/tmp/reloaded.tif"),
            new_src,
            utm_frame(1.0),
            99,
        )
        .expect("replace reloaded");
    assert_eq!(old_src, shared_src);
    assert_eq!(l1.single_asset().expect("single").source_id(), new_src_id);
    assert_eq!(l1.single_asset().expect("single").geo().relaid(), 99);
    assert_eq!(
        l1.reload_target().map(|(p, _)| p),
        Some(Path::new("/tmp/reloaded.tif"))
    );
    assert!(!l1.is_reloading());
    assert!(l1.matches_reload_seq(prep2.reload_seq));
    assert!(l1.to_summary(0, false, true, false).last_error.is_none());

    // Rebinding CRS increments epoch and clears errors.
    let epoch_before = l1
        .single_asset()
        .expect("single")
        .geo()
        .crs_override_epoch();
    l1.apply_rebound_frame(utm_frame(20.0), Some(CrsOverride::Epsg(32637)), 100);
    let l1_geo = l1.single_asset().expect("single").geo();
    assert_eq!(l1_geo.crs_override_epoch(), epoch_before + 1);
    assert_eq!(l1_geo.crs_override(), Some(&CrsOverride::Epsg(32637)));
    assert_eq!(l1_geo.relaid(), 100);
}

#[test]
fn multi_stream_appetite_weight_and_opt_in_pin_root() {
    use crate::layers::asset::{GeoBinding, LayerOrigin, RasterAsset};
    use crate::layers::band_math::BandMathStyle;
    use veldmap_core::tile::{BandKey, PixelFormat, TileStreamSpec};

    let mut stack = LayerStack::default();
    let mut layer = make_layer(10, 10, 10.0);
    assert!(
        layer.pin_root(),
        "local raster layers opt into root pinning by default"
    );
    layer.set_pin_root(false);
    assert!(!layer.pin_root());

    // Reloading preserves opt-in `pin_root` flag.
    let reloaded_src = StubSource::arc(11, 512, 512);
    layer.replace_reloaded(
        PathBuf::from("/tmp/reloaded.tif"),
        reloaded_src,
        utm_frame(10.0),
        2,
    );
    assert!(
        !layer.pin_root(),
        "replace_reloaded must preserve pin_root=false"
    );

    stack.push(layer);
    let mut pinned = Vec::new();
    stack.extend_pinned_root_streams(&mut pinned);
    assert!(
        pinned.is_empty(),
        "unpinned layer must not opt into pinned root streams"
    );
    stack
        .get_mut(LayerId(10))
        .expect("layer")
        .set_pin_root(true);
    stack.extend_pinned_root_streams(&mut pinned);
    assert_eq!(pinned.len(), 1);
    stack.extend_pinned_root_streams(&mut pinned);
    assert_eq!(pinned.len(), 1);

    // Multi-asset BandMath layer tracks independent per-stream tile bytes,
    // excludes disabled QA from active streams / appetite / pinned roots, and
    // deduplicates shared StreamKeys across the stack.
    let make_asset = |tag: u8, band: u16, format: PixelFormat| {
        let src = StubSource::arc(tag, 512, 512);
        let mut meta = src
            .pyramid_meta(veldmap_raster::DISPLAY_STREAM_SPEC)
            .expect("meta");
        meta.spec = TileStreamSpec {
            band: BandKey::Index(band),
            format,
            gutter: 0,
            decode_rev: 0,
        };
        let geo = GeoBinding::new(utm_frame(10.0), 512, 512, meta.max_level(), None, 1);
        RasterAsset::new(
            format!("B{band}"),
            LayerOrigin::Local {
                path: PathBuf::from(format!("/tmp/b{tag}.tif")),
            },
            src,
            geo,
            meta,
        )
    };
    let mut bm = OverlayLayer::from_band_math(
        LayerId(20),
        "NDVI + SCL".to_owned(),
        vec![
            make_asset(21, 0, PixelFormat::R32Float),
            make_asset(21, 1, PixelFormat::R32Float),
        ],
        Some(make_asset(22, 0, PixelFormat::R8Uint)),
        BandMathStyle::from_recipe_id("ndvi", None, true),
        true,
        1.0,
    );
    let stream_keys: Vec<_> = bm.streams().map(|s| s.stream_key()).collect();
    assert_eq!(stream_keys.len(), 3);
    let (k0, k1, kscl) = (stream_keys[0], stream_keys[1], stream_keys[2]);
    bm.observe_stream_tile_bytes(k0, 2_000_000);
    bm.observe_stream_tile_bytes(k1, 1_500_000);
    bm.observe_stream_tile_bytes(kscl, 262_144);

    assert_eq!(bm.appetite_weight_bytes(), 2_000_000 + 1_500_000 + 262_144);
    let mut bm_stack = LayerStack::default();
    bm_stack.push(bm);
    assert_eq!(
        bm_stack.total_appetite_weight_bytes(),
        2_000_000 + 1_500_000 + 262_144
    );

    // Adding a second layer sharing `k0` deduplicates shared StreamKeys and
    // keeps the max observed tile weight per StreamKey.
    let mut shared_dup = OverlayLayer::from_band_math(
        LayerId(21),
        "Shared Dup".to_owned(),
        vec![
            make_asset(21, 0, PixelFormat::R32Float),
            make_asset(23, 0, PixelFormat::R32Float),
        ],
        None,
        BandMathStyle::from_recipe_id("ndvi", None, false),
        true,
        1.0,
    );
    let k_unique = shared_dup.streams().nth(1).expect("band 1").stream_key();
    shared_dup.observe_stream_tile_bytes(k0, 2_500_000);
    shared_dup.observe_stream_tile_bytes(k_unique, 1_600_000);
    bm_stack.push(shared_dup);
    assert_eq!(
        bm_stack.total_appetite_weight_bytes(),
        2_500_000 + 1_500_000 + 262_144 + 1_600_000
    );

    // Disabling QA removes it from active streams, appetite weight, and pinned roots.
    let bm_ref = bm_stack.get_mut(LayerId(20)).expect("bm");
    assert_eq!(
        bm_ref.apply_band_math_edit(crate::layers::BandMathEdit::SetQaMaskEnabled(false)),
        (true, vec![kscl])
    );
    assert_eq!(bm_ref.active_stream_count(), 2);
    assert_eq!(bm_ref.streams().count(), 2);
    assert_eq!(
        bm_stack.total_appetite_weight_bytes(),
        2_500_000 + 1_500_000 + 1_600_000
    );
    let mut bm_pinned = Vec::new();
    bm_stack.extend_pinned_root_streams(&mut bm_pinned);
    assert_eq!(bm_pinned, vec![k0, k1, k_unique]);
}

#[test]
fn scientific_band_switch_stats_generation_and_saved_style_transitions() {
    use crate::layers::style::{LayerStyleSpec, StretchPreset, TrackStyleSpec};
    use crate::render::CategoricalPaletteId;
    use veldmap_core::tile::{BandKey, PixelFormat};
    use veldmap_raster::{BandStats, DISPLAY_STREAM_SPEC, stream_spec_for_band};

    let sample_stats = |lo: f64, hi: f64| {
        Arc::new(BandStats {
            min: lo,
            max: hi,
            p2: lo + 1.0,
            p98: hi - 1.0,
            db_min: Some(-20.0),
            db_max: Some(0.0),
            db_p2: Some(-18.0),
            db_p98: Some(-2.0),
            sample_count: 100,
            histogram: [0; 64],
            db_histogram: [0; 64],
        })
    };

    // Restoring `SourceColorMap` on a source without a TIFF ColorMap falls back cleanly.
    let src = StubSource::arc(21, 512, 512);
    let mut layer = OverlayLayer::from_source(
        LayerId(21),
        PathBuf::from("/tmp/sci.tif"),
        src,
        utm_frame(10.0),
        LayerInitOptions {
            visible: true,
            opacity: 1.0,
            crs_override: None,
            style: Some(LayerStyleSpec {
                track: Some(TrackStyleSpec::Categorical {
                    palette: Some(CategoricalPaletteId::SourceColorMap),
                }),
                ..LayerStyleSpec::default()
            }),
            local_lens: None,
        },
        1,
    );
    assert!(
        layer.saved_style().is_none(),
        "untouched default Display saves as None"
    );
    assert!(matches!(
        layer.to_summary(0, false, false, false).kind,
        crate::layers::LayerSummaryKind::SingleRaster(ref s) if s.categorical.is_none()
    ));

    // Switch to Band 0 Scientific, load stats, apply custom range.
    let b0_spec = stream_spec_for_band(BandKey::Index(0), PixelFormat::R32Float);
    let b1_spec = stream_spec_for_band(BandKey::Index(1), PixelFormat::R32Float);
    assert!(layer.set_active_stream(b0_spec).expect("switch b0").0);
    assert_eq!(layer.needs_band_stats(), Some(BandKey::Index(0)));

    let source_id = layer.single_asset().expect("single asset").source_id();
    let tok1 = CancelToken::new();
    layer.begin_stats_job(1, tok1.clone());
    assert!(layer.style().scientific().is_loading());
    // Stale job_id cannot clobber active job 1.
    assert!(!layer.apply_band_stats_empty(source_id, BandKey::Index(0), 99));
    assert!(layer.style().scientific().is_loading());
    // Cancelled job resets back to NotRequested (never poisons Empty).
    assert!(layer.apply_band_stats_cancelled(source_id, BandKey::Index(0), 1));
    assert_eq!(layer.needs_band_stats(), Some(BandKey::Index(0)));

    layer.begin_stats_job(2, CancelToken::new());
    assert!(layer.apply_band_stats_ready(source_id, BandKey::Index(0), sample_stats(0.0, 100.0)));
    assert_eq!(
        (
            layer.style().scientific().min(),
            layer.style().scientific().max()
        ),
        (1.0, 99.0)
    );

    assert!(layer.style_mut().set_stretch_range(10.0, 80.0));
    assert_eq!(layer.style().scientific().preset(), StretchPreset::Custom);
    // No-op range and preset calls return false.
    assert!(!layer.style_mut().set_stretch_range(10.0, 80.0));
    assert!(!layer.style_mut().set_stretch_preset(StretchPreset::Custom));
    assert!(layer.saved_style().is_some());

    // Toggling Display -> back to SAME Band 0 preserves Ready stats and custom bounds.
    assert!(
        layer
            .set_active_stream(DISPLAY_STREAM_SPEC)
            .expect("display")
            .0
    );
    assert!(layer.set_active_stream(b0_spec).expect("back to b0").0);
    assert_eq!(layer.needs_band_stats(), None);
    assert_eq!(
        (
            layer.style().scientific().min(),
            layer.style().scientific().max()
        ),
        (10.0, 80.0)
    );
    assert_eq!(layer.style().scientific().preset(), StretchPreset::Custom);

    // Switching to DIFFERENT Band 1 resets Custom -> Percentile2_98 so new stats apply cleanly.
    assert!(layer.set_active_stream(b1_spec).expect("switch b1").0);
    assert_eq!(
        layer.style().scientific().preset(),
        StretchPreset::Percentile2_98
    );
    assert_eq!(layer.needs_band_stats(), Some(BandKey::Index(1)));
    assert!(layer.apply_band_stats_ready(
        source_id,
        BandKey::Index(1),
        sample_stats(500.0, 1000.0)
    ));
    assert_eq!(
        (
            layer.style().scientific().min(),
            layer.style().scientific().max()
        ),
        (501.0, 999.0)
    );
}

#[test]
fn terrain_drape_z_order_and_four_consumer_semantics() {
    use veldmap_core::tile::{BandKey, PixelFormat};
    use veldmap_raster::stream_spec_for_band;

    use crate::colormap::ColormapId;
    use crate::layers::cursor::{
        resolve_all_layer_probes, resolve_topmost_probe_for_test as resolve_topmost_probe,
    };
    use crate::layers::dem_mosaic::DemMosaicOpenRequest;
    use crate::layers::{DemMosaicEdit, ReliefEdit};
    use crate::terrain::{ReliefBlendMode, ReliefMode};

    // Place Terrain Drape DemMosaic at index 0 (bottom of raw LayerStack) and
    // an optical scientific SingleRaster (10 m/px) at index 1 (top of raw stack).
    let mut stack = LayerStack::default();
    let drape_id = LayerId(100);
    let optical_id = LayerId(200);

    let drape_layer =
        OverlayLayer::from_dem_mosaic(drape_id, DemMosaicOpenRequest::cop_dem_glo30());
    assert!(drape_layer.is_terrain_drape());
    assert!(drape_layer.is_multiply_hillshade());

    let mut optical_layer = make_layer(200, 7, 10.0);
    let b0_spec = stream_spec_for_band(BandKey::Index(0), PixelFormat::R32Float);
    assert!(
        optical_layer
            .set_active_stream(b0_spec)
            .expect("scientific")
            .0
    );
    assert!(!optical_layer.is_terrain_drape());

    stack.push(drape_layer);
    stack.push(optical_layer);

    // Z-order consumer: effective top-to-bottom pins Terrain Drape above optical
    // even though Terrain Drape sits at index 0 in raw LayerStack!
    let eff_ids: Vec<LayerId> = stack
        .iter_effective_top_to_bottom()
        .map(OverlayLayer::id)
        .collect();
    assert_eq!(eff_ids, vec![drape_id, optical_id]);

    // Consumer 2: topmost_visible_source_pixel_size_m ignores Multiply drape
    // and returns the underlying 10 m optical layer's GSD, while falling back
    // to bare 30 m terrain drape when no optical layer is visible.
    let (px_x, px_y) = stack
        .topmost_visible_source_pixel_size_m()
        .expect("optical GSD");
    assert!((px_x - 10.0).abs() < 1.0 && (px_y - 10.0).abs() < 1.0);
    assert!(stack.get_mut(optical_id).unwrap().set_visible(false));
    let (bare_px, _) = stack
        .topmost_visible_source_pixel_size_m()
        .expect("bare terrain drape GSD fallback");
    assert!((bare_px - 30.0).abs() < 1.0);
    assert!(stack.get_mut(optical_id).unwrap().set_visible(true));

    // Consumer 3: topmost_colorbar_info falls through Hillshade Multiply to the
    // underlying optical scientific colorbar.
    let cb_hillshade = stack.topmost_colorbar_info().expect("optical colorbar");
    assert!(
        cb_hillshade.title.contains("layer_200"),
        "Hillshade Multiply must fall through to optical colorbar, got {}",
        cb_hillshade.title
    );

    // Consumer 4: Hover (resolve_topmost_probe) lets Hillshade Multiply fall
    // through to the underlying optical layer, while Click-to-Inspect
    // (resolve_all_layer_probes) reports BOTH Terrain Drape and optical!
    let fp = stack
        .get(optical_id)
        .unwrap()
        .footprint()
        .expect("footprint");
    let hover_probe = resolve_topmost_probe(&stack, fp.lat, fp.lon, None).expect("hover probe");
    assert_eq!(
        hover_probe.layer_id, optical_id,
        "hover must fall through Hillshade Multiply drape to optical layer"
    );
    let all_probes_coarse = resolve_all_layer_probes(&stack, fp.lat, fp.lon, None);
    let coarse_ids: Vec<LayerId> = all_probes_coarse.iter().map(|p| p.layer_id).collect();
    assert_eq!(
        coarse_ids,
        vec![optical_id],
        "orbital too_coarse DemMosaic must be skipped by Click-to-Inspect"
    );

    // Once zoomed in (`too_coarse == false`), Click-to-Inspect reports Terrain Drape
    // followed by the underlying optical layer.
    if let crate::layers::layer::LayerKind::DemMosaic(dm) =
        stack.get_mut(drape_id).unwrap().kind_mut()
    {
        let coord =
            crate::layers::dem_mosaic::GeocellCoord::from_lat_lon(fp.lat, fp.lon).expect("geocell");
        dm.update_visible_geocells(crate::layers::dem_mosaic::VisibleGeocellQuery::Geocells {
            coords: vec![coord],
            tier: crate::layers::dem_mosaic::DemMosaicLodTier::Detailed,
        });
    }
    let all_probes = resolve_all_layer_probes(&stack, fp.lat, fp.lon, None);
    let all_ids: Vec<LayerId> = all_probes.iter().map(|p| p.layer_id).collect();
    assert_eq!(
        all_ids,
        vec![drape_id, optical_id],
        "Click-to-Inspect must report Terrain Drape followed by underlying optical layer"
    );

    // Switch Terrain Drape to opaque Slope -> NO LONGER pinned on top (`!is_terrain_drape()`),
    // returns to normal stack z-order (`[optical_id, drape_id]`)!
    assert!(
        stack
            .get_mut(drape_id)
            .unwrap()
            .apply_dem_mosaic_edit(DemMosaicEdit::Relief(ReliefEdit::Mode(ReliefMode::Slope)))
    );
    assert!(!stack.get(drape_id).unwrap().is_multiply_hillshade());
    assert!(
        !stack.get(drape_id).unwrap().is_terrain_drape(),
        "opaque Slope must NOT be pinned as Terrain Drape"
    );
    let opaque_order: Vec<LayerId> = stack
        .iter_effective_top_to_bottom()
        .map(OverlayLayer::id)
        .collect();
    assert_eq!(
        opaque_order,
        vec![optical_id, drape_id],
        "opaque Slope must obey normal stack z-order"
    );

    // Move opaque COP-DEM above optical in normal stack order -> surfaces Slope colorbar & 30 m GSD!
    assert!(stack.move_up(drape_id));
    let cb_slope = stack.topmost_colorbar_info().expect("slope colorbar");
    assert!(cb_slope.title.contains("Slope"));
    let (slope_px, _) = stack
        .topmost_visible_source_pixel_size_m()
        .expect("slope DEM GSD");
    assert!((slope_px - 30.0).abs() < 1.0);

    // Switch to Elevation (m) -> surfaces hypsometric Terrain colorbar with metres unit!
    assert!(
        stack
            .get_mut(drape_id)
            .unwrap()
            .apply_dem_mosaic_edit(DemMosaicEdit::Relief(ReliefEdit::Mode(
                ReliefMode::Elevation
            )))
    );
    assert!(!stack.get(drape_id).unwrap().is_terrain_drape());
    let cb_elev = stack.topmost_colorbar_info().expect("elevation colorbar");
    assert!(cb_elev.title.contains("Elevation"));
    assert_eq!(cb_elev.units.as_deref(), Some("m"));
    assert_eq!(cb_elev.colormap, ColormapId::Terrain);

    // When DemMosaic becomes `too_coarse`, its colorbar MUST hide cleanly (no orphaned legend)!
    if let crate::layers::layer::LayerKind::DemMosaic(dm) =
        stack.get_mut(drape_id).unwrap().kind_mut()
    {
        dm.update_visible_geocells(crate::layers::dem_mosaic::VisibleGeocellQuery::TooCoarse);
    }
    assert!(
        stack.get(drape_id).unwrap().colorbar_info().is_none(),
        "too_coarse DemMosaic must NEVER emit an orphaned Elevation/Slope colorbar"
    );
    // Restore active geocells to test Aspect & Hillshade Normal.
    if let crate::layers::layer::LayerKind::DemMosaic(dm) =
        stack.get_mut(drape_id).unwrap().kind_mut()
    {
        let coord =
            crate::layers::dem_mosaic::GeocellCoord::from_lat_lon(fp.lat, fp.lon).expect("geocell");
        dm.update_visible_geocells(crate::layers::dem_mosaic::VisibleGeocellQuery::Geocells {
            coords: vec![coord],
            tier: crate::layers::dem_mosaic::DemMosaicLodTier::Detailed,
        });
    }

    // Switch to Aspect -> surfaces cyclic 0°–360° Aspect colorbar!
    assert!(
        stack
            .get_mut(drape_id)
            .unwrap()
            .apply_dem_mosaic_edit(DemMosaicEdit::Relief(ReliefEdit::Mode(ReliefMode::Aspect)))
    );
    let cb_aspect = stack.topmost_colorbar_info().expect("aspect colorbar");
    assert!(cb_aspect.title.contains("Aspect"));
    assert_eq!(cb_aspect.colormap, ColormapId::AspectCyclic);
    assert!((cb_aspect.min - 0.0).abs() < 1e-6);
    assert!((cb_aspect.max - 360.0).abs() < 1e-6);

    // Switch back to Hillshade Normal -> opaque (`!is_terrain_drape()`), falls through colorbar.
    assert!(
        stack
            .get_mut(drape_id)
            .unwrap()
            .apply_dem_mosaic_edit(DemMosaicEdit::Relief(ReliefEdit::Mode(
                ReliefMode::Hillshade
            )))
    );
    assert!(
        stack
            .get_mut(drape_id)
            .unwrap()
            .apply_dem_mosaic_edit(DemMosaicEdit::Relief(ReliefEdit::BlendMode(
                ReliefBlendMode::Normal
            )))
    );
    assert!(!stack.get(drape_id).unwrap().is_terrain_drape());
    let cb_back = stack.topmost_colorbar_info().expect("optical colorbar");
    assert!(cb_back.title.contains("layer_200"));
}

struct U16StubSource {
    fp: SourceFingerprint,
    src: SourceId,
    desc: RasterDescription,
    downgrade_gutter_to_zero: bool,
}

impl U16StubSource {
    fn arc(tag: u8, nodata: Option<f64>, downgrade_gutter_to_zero: bool) -> Arc<dyn RasterSource> {
        use veldmap_core::tile::{BandKey, PixelFormat};
        use veldmap_raster::{BandInfo, SampleType};

        let fp = SourceFingerprint::from_digest([tag; 32]);
        let src = SourceId::from_stable_key(&format!("u16-stub-{tag}"));
        let desc = RasterDescription {
            width: 512,
            height: 512,
            bands: vec![
                BandInfo {
                    band_key: BandKey::Display,
                    index: 0,
                    name: None,
                    units: None,
                    pixel_format: PixelFormat::Rgba8UnormSrgb,
                    sample_type: SampleType::U16,
                    scale: 1.0,
                    offset: 0.0,
                    has_embedded_scale_offset: false,
                    nodata,
                    channels: 1,
                    has_alpha: false,
                    has_sparse_chunks: false,
                },
                BandInfo {
                    band_key: BandKey::Index(0),
                    index: 0,
                    name: Some("B04".to_owned()),
                    units: None,
                    pixel_format: PixelFormat::R32Float,
                    sample_type: SampleType::U16,
                    scale: 0.0001,
                    offset: -0.1,
                    has_embedded_scale_offset: true,
                    nodata,
                    channels: 1,
                    has_alpha: false,
                    has_sparse_chunks: false,
                },
            ],
            ties: Vec::new(),
            placement: None,
            geographic_crs: None,
            vertical_datum: None,
            vertical_units: None,
            vertical_units_explicit: false,
            binding_trouble: None,
            levels: vec![LevelPlan {
                serve: ServeMode::Pointwise,
                estimated_peak_bytes: 1024,
                fits: true,
            }],
        };
        Arc::new(Self {
            fp,
            src,
            desc,
            downgrade_gutter_to_zero,
        })
    }
}

impl RasterSource for U16StubSource {
    fn fingerprint(&self) -> SourceFingerprint {
        self.fp
    }

    fn source_id(&self) -> SourceId {
        self.src
    }

    fn description(&self) -> &RasterDescription {
        &self.desc
    }

    fn default_stream_spec(&self) -> veldmap_core::tile::TileStreamSpec {
        veldmap_raster::preferred_scientific_stream_spec(
            &self.desc,
            veldmap_core::tile::BandKey::Index(0),
            veldmap_core::tile::NodataOverride::Source,
        )
    }

    fn pyramid_meta(
        &self,
        spec: veldmap_core::tile::TileStreamSpec,
    ) -> Result<veldmap_raster::PyramidMeta, RasterError> {
        let resolved = if self.downgrade_gutter_to_zero && spec.gutter > 0 {
            spec.with_gutter(0)
        } else {
            spec
        };
        Ok(veldmap_raster::PyramidMeta {
            source: self.src,
            spec: resolved,
            levels: self.desc.levels.clone(),
        })
    }

    fn pass_peak_bytes(&self, _spec: veldmap_core::tile::TileStreamSpec) -> u64 {
        1024
    }

    fn produce_pass(
        &self,
        _spec: veldmap_core::tile::TileStreamSpec,
        _ctx: &DecodeContext<'_>,
        _emit: TileEmit<'_>,
    ) -> Result<(), RasterError> {
        Ok(())
    }

    fn sample_band(
        &self,
        _spec: veldmap_core::tile::TileStreamSpec,
        _px: u32,
        _py: u32,
        _ctx: &DecodeContext<'_>,
    ) -> Result<veldmap_raster::BandSample, RasterError> {
        Ok(veldmap_raster::BandSample::Unavailable)
    }
}

#[test]
fn u16_relief_layer_with_gutter_zero_fallback_preserves_r32f_on_nodata_override() {
    use veldmap_core::tile::{BandKey, NodataOverride, PixelFormat};
    use veldmap_raster::relief_stream_spec_for_band;

    use crate::layers::asset::LayerOrigin;
    use crate::layers::layer::{SingleRasterPartsInput, build_single_raster_parts};
    use crate::layers::{LayerStyleSpec, ReliefStyleSpec, SingleRasterEdit, TrackStyleSpec};

    let source = U16StubSource::arc(41, Some(0.0), true);
    let mut layer = OverlayLayer::from_source(
        LayerId(41),
        PathBuf::from("/tmp/u16_dem_gutter0.tif"),
        Arc::clone(&source),
        utm_frame(30.0),
        LayerInitOptions {
            visible: true,
            opacity: 1.0,
            crs_override: None,
            style: Some(LayerStyleSpec {
                band_index: Some(0),
                track: Some(TrackStyleSpec::Relief(ReliefStyleSpec::default())),
                ..LayerStyleSpec::default()
            }),
            local_lens: None,
        },
        1,
    );

    assert!(layer.style().is_relief());
    let initial_spec = layer.single_asset().expect("single").meta().spec;
    assert_eq!(initial_spec.format, PixelFormat::R32Float);
    assert_eq!(initial_spec.gutter, 0);
    assert!(!initial_spec.is_scientific_u16());

    for ov in [
        NodataOverride::Value(0.0),
        NodataOverride::Disabled,
        NodataOverride::Value(-9999.0),
        NodataOverride::Source,
    ] {
        let (changed, _) = layer.apply_single_raster_edit(SingleRasterEdit::SetNodataOverride(ov));
        assert!(changed, "nodata edit {ov:?} should apply");
        assert!(layer.style().is_relief());
        let spec = layer.single_asset().expect("single").meta().spec;
        assert_eq!(
            spec.format,
            PixelFormat::R32Float,
            "Relief layer with gutter=0 fallback must stay R32Float under {ov:?}"
        );
        assert_eq!(spec.gutter, 0);
        assert!(!spec.is_scientific_u16());
        assert_eq!(
            spec,
            relief_stream_spec_for_band(BandKey::Index(0))
                .with_gutter(0)
                .with_nodata_override(ov),
            "Relief gutter=0 spec must carry exact single-hashed decode_rev under {ov:?}"
        );

        // Fresh build_single_raster_parts with the same Relief style + nodata_override
        // must produce the identical TileStreamSpec.
        let (rebuilt_asset, rebuilt_style) = build_single_raster_parts(SingleRasterPartsInput {
            name: "u16_dem_gutter0".to_owned(),
            origin: LayerOrigin::Local {
                path: PathBuf::from("/tmp/u16_dem_gutter0.tif"),
            },
            source: Arc::clone(&source),
            frame: utm_frame(30.0),
            crs_override: None,
            style: Some(LayerStyleSpec {
                band_index: Some(0),
                track: Some(TrackStyleSpec::Relief(ReliefStyleSpec::default())),
                nodata_override: ov,
                ..LayerStyleSpec::default()
            }),
            relaid: 1,
        });
        assert!(rebuilt_style.is_relief());
        assert_eq!(rebuilt_asset.meta().spec, spec);
    }
}

#[test]
fn build_single_raster_parts_and_set_nodata_override_produce_identical_specs() {
    use veldmap_core::tile::{NodataOverride, PixelFormat};

    use crate::layers::asset::LayerOrigin;
    use crate::layers::layer::{SingleRasterPartsInput, build_single_raster_parts};
    use crate::layers::{LayerStyleSpec, TrackStyleSpec};

    let source = U16StubSource::arc(42, Some(0.0), false);
    let sequence = [
        (NodataOverride::Source, PixelFormat::R16Uint, true),
        (NodataOverride::Value(0.0), PixelFormat::R16Uint, true),
        (NodataOverride::Value(-9999.0), PixelFormat::R32Float, false),
        (NodataOverride::Value(0.0), PixelFormat::R16Uint, true),
        (NodataOverride::Disabled, PixelFormat::R16Uint, true),
    ];

    let sci_track = TrackStyleSpec::Scientific {
        stretch_preset: None,
        stretch_min: None,
        stretch_max: None,
        custom_stretch_range: false,
        colormap: None,
        invert_colormap: false,
    };
    for track in [Some(sci_track), None] {
        let (mut mutated_asset, _) = build_single_raster_parts(SingleRasterPartsInput {
            name: "s2_b04".to_owned(),
            origin: LayerOrigin::Local {
                path: PathBuf::from("/tmp/s2_b04.tif"),
            },
            source: Arc::clone(&source),
            frame: utm_frame(10.0),
            crs_override: None,
            style: Some(LayerStyleSpec {
                band_index: track.as_ref().map(|_| 0),
                track: track.clone(),
                nodata_override: NodataOverride::Source,
                ..LayerStyleSpec::default()
            }),
            relaid: 1,
        });

        for &(ov, expected_fmt, expected_sci_u16) in &sequence {
            let _ = mutated_asset
                .set_nodata_override(ov, false)
                .expect("set_nodata_override");
            let mutated_spec = mutated_asset.meta().spec;
            assert_eq!(
                mutated_spec.format, expected_fmt,
                "track={track:?}, ov={ov:?} mutated format"
            );
            assert_eq!(
                mutated_spec.is_scientific_u16(),
                expected_sci_u16,
                "track={track:?}, ov={ov:?} mutated scientific_u16"
            );

            let (built_asset, _) = build_single_raster_parts(SingleRasterPartsInput {
                name: "s2_b04".to_owned(),
                origin: LayerOrigin::Local {
                    path: PathBuf::from("/tmp/s2_b04.tif"),
                },
                source: Arc::clone(&source),
                frame: utm_frame(10.0),
                crs_override: None,
                style: Some(LayerStyleSpec {
                    band_index: track.as_ref().map(|_| 0),
                    track: track.clone(),
                    nodata_override: ov,
                    ..LayerStyleSpec::default()
                }),
                relaid: 1,
            });
            assert_eq!(
                built_asset.meta().spec,
                mutated_spec,
                "build_single_raster_parts must match set_nodata_override bit-for-bit for track={track:?}, ov={ov:?}"
            );
        }
    }

    // Also verify Display and Categorical tracks produce identical single-hashed
    // specs between build_single_raster_parts and set_nodata_override.
    for track in [
        TrackStyleSpec::Display,
        TrackStyleSpec::Categorical { palette: None },
    ] {
        let ov = NodataOverride::Value(0.0);
        let (mut mutated_asset, _) = build_single_raster_parts(SingleRasterPartsInput {
            name: "s2_b04".to_owned(),
            origin: LayerOrigin::Local {
                path: PathBuf::from("/tmp/s2_b04.tif"),
            },
            source: Arc::clone(&source),
            frame: utm_frame(10.0),
            crs_override: None,
            style: Some(LayerStyleSpec {
                band_index: Some(0),
                track: Some(track.clone()),
                nodata_override: NodataOverride::Source,
                ..LayerStyleSpec::default()
            }),
            relaid: 1,
        });
        let _ = mutated_asset
            .set_nodata_override(ov, false)
            .expect("set_nodata_override");

        let (built_asset, _) = build_single_raster_parts(SingleRasterPartsInput {
            name: "s2_b04".to_owned(),
            origin: LayerOrigin::Local {
                path: PathBuf::from("/tmp/s2_b04.tif"),
            },
            source: Arc::clone(&source),
            frame: utm_frame(10.0),
            crs_override: None,
            style: Some(LayerStyleSpec {
                band_index: Some(0),
                track: Some(track.clone()),
                nodata_override: ov,
                ..LayerStyleSpec::default()
            }),
            relaid: 1,
        });
        assert_eq!(
            built_asset.meta().spec,
            mutated_asset.meta().spec,
            "build_single_raster_parts must match set_nodata_override for track={track:?}"
        );
    }
}
