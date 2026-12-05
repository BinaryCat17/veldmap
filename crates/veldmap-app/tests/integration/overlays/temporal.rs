//! Dual-epoch `TemporalDiff` (`N=1` & `N=2`) and 0%-bleed-through
//! `TemporalCrossFade` (`DirectDisplay` & `BandMathRgb` + swipe clipping)
//! headless GPU tests.

use std::sync::Arc;

use veldmap_app::gpu_tiles::{GpuTile, GpuTileCache};
use veldmap_app::render::{
    ColormapId, DrawBandEpoch, DrawBandMathLayer, DrawBandMathMode, DrawDisplayEpoch,
    DrawDisplayMosaicLayer, DrawOverlayContent, DrawOverlayLayer, DrawOverlayPatch,
    DrawOverlayTrack, DrawQaMaskConfig, DrawScratchMask, DrawTemporalCrossFadeLayer,
    DrawTemporalCrossFadeSource, DrawTemporalDiffLayer, OverlayMeshKey, RenderParams,
    SwipeRenderState, WarpPatchSet,
};
use veldmap_core::expr::{BandExpr, DiffSign};
use veldmap_core::geo::{Camera, Frame, Projection};
use veldmap_core::tile::{BandKey, MIN_WARP_SEGMENTS, QuadtreeConfig, SourceId};

use crate::common::{
    TestGlobe, build_empty_snapshot, pixel_at, render_srgb, render_with, shared_headless_device,
};

use super::{
    scratch_band, single_patch_layer, upload_overlay_tile, upload_r8u_tile, upload_r32f_tile,
    utm37_test_frame,
};

#[test]
fn temporal_scalar_diff_n1_and_n2_preserve_zero_diff_and_independent_scl_masks() {
    let Some((device, queue)) = shared_headless_device() else {
        return;
    };

    let (width, height) = (128u32, 128u32);
    let mut globe = TestGlobe::new_srgb(device);
    let mut gpu_cache = GpuTileCache::new(16 * 1024 * 1024);

    let frame_a = utm37_test_frame();
    // Non-co-registered Epoch B on a 256x256 (half-res) grid covering the same
    // geographic footprint to prove screen-space diff works across mismatched
    // carrier grids without CPU reprojection.
    let utm37 = Projection::from_epsg(32637).expect("UTM 37N");
    let frame_b = Arc::new(
        Frame::from_pixel_affine(
            utm37,
            [200.0, 0.0, 500_000.0, 0.0, -200.0, 5_250_000.0],
            256,
            256,
        )
        .expect("utm37 20m"),
    );

    let (clat, clon) = frame_a.geodetic(0.5, 0.5);
    let cam = Camera::at(clat, clon, 25_000.0);
    let config = QuadtreeConfig::default();

    // Solid green base layer beneath TemporalDiff so discarded/masked pixels
    // are unmistakably pure green (0, 255, 0), whereas valid 0.0 diff on RdBu
    // over [-1, 1] is near-white (~247, ~247, ~247).
    let src_base = SourceId::new(1100);
    let (_, tex_base) =
        upload_overlay_tile(device, queue, &mut gpu_cache, src_base, 16, 16, |_, _| {
            [0, 255, 0, 255]
        });
    let is_green_base = |px: [u8; 4]| px[0] < 25 && px[1] > 230 && px[2] < 25;

    // 1. N = 2 scalar diff (dNDVI = NDVI(B) - NDVI(A)) across 4 quadrants:
    //   TL (x<16, y<16): Epoch A NDVI = +0.5, Epoch B NDVI = +0.5 -> dNDVI = 0.0 (valid zero -> RdBu white!)
    //   TR (x>=16, y<16): Epoch A NDVI = -0.5, Epoch B NDVI = +0.5 -> dNDVI = +1.0 (RdBu high = blue)
    //   BL (x<16, y>=16): Epoch A has SCL = 9 (Cloud High), Epoch B has NO SCL mask -> A is masked -> discard to green base!
    //   BR (x>=16, y>=16): Epoch A has valid SCL = 4 (Vegetation), Epoch B has NO SCL mask, NDVI(A)=+0.5, NDVI(B)=-0.5 -> dNDVI = -1.0 (RdBu low = red), proving Epoch A's mask does NOT bleed into Epoch B!
    let (src_a_nir, src_a_red, src_a_scl) = (
        SourceId::new(1101),
        SourceId::new(1102),
        SourceId::new(1103),
    );
    let (src_b_nir, src_b_red) = (SourceId::new(1104), SourceId::new(1105));

    let (_, tex_a_nir) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        src_a_nir,
        BandKey::Index(0),
        32,
        32,
        |x, y| if x >= 16 && y < 16 { 0.25 } else { 0.75 },
    );
    let (_, tex_a_red) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        src_a_red,
        BandKey::Index(0),
        32,
        32,
        |x, y| if x >= 16 && y < 16 { 0.75 } else { 0.25 },
    );
    let (_, tex_a_scl) =
        upload_r8u_tile(device, queue, &mut gpu_cache, src_a_scl, 32, 32, |x, y| {
            if x < 16 && y >= 16 { 9 } else { 4 }
        });
    let (_, tex_b_nir) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        src_b_nir,
        BandKey::Index(0),
        32,
        32,
        |x, y| if x >= 16 && y >= 16 { 0.25 } else { 0.75 },
    );
    let (_, tex_b_red) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        src_b_red,
        BandKey::Index(0),
        32,
        32,
        |x, y| if x >= 16 && y >= 16 { 0.75 } else { 0.25 },
    );

    let diff_n2 = DrawTemporalDiffLayer {
        expr: BandExpr::normalized_diff(0, 1).compile().expect("ndvi"),
        diff_sign: DiffSign::PostMinusPre,
        colormap: ColormapId::RdBu,
        invert_colormap: false,
        stretch_min: -1.0,
        stretch_max: 1.0,
        qa_mask: DrawQaMaskConfig {
            enabled: true,
            gpu_mode: 0,
            mask_bits: 1u32 << 9,
            dilate_mask_bits: 1u32 << 9,
            dilate_radius_px: 0,
        },
        epoch_a: vec![DrawBandEpoch {
            bands: vec![
                scratch_band(
                    &frame_a,
                    src_a_nir,
                    1,
                    512,
                    512,
                    1.0,
                    0.0,
                    Arc::clone(&tex_a_nir),
                ),
                scratch_band(
                    &frame_a,
                    src_a_red,
                    2,
                    512,
                    512,
                    1.0,
                    0.0,
                    Arc::clone(&tex_a_red),
                ),
            ],
            qa: Some(DrawScratchMask {
                warp: WarpPatchSet {
                    frame: Arc::clone(&frame_a),
                    image_width: 512,
                    image_height: 512,
                    segments: MIN_WARP_SEGMENTS,
                    patches: vec![DrawOverlayPatch {
                        mesh_key: OverlayMeshKey {
                            source: src_a_scl,
                            relaid: 3,
                            level: 0,
                            x: 0,
                            y: 0,
                            layout: veldmap_app::render::OverlayVertexLayout::Standard,
                        },
                        cell_rect: [0.0, 0.0, 512.0, 512.0],
                        uv_rect: [0.0, 0.0, 1.0, 1.0],
                        carrier_level: 0,
                        texture: Arc::clone(&tex_a_scl),
                    }],
                },
                nodata_value: None,
            }),
        }],
        epoch_b: vec![DrawBandEpoch {
            bands: vec![
                scratch_band(
                    &frame_b,
                    src_b_nir,
                    4,
                    256,
                    256,
                    1.0,
                    0.0,
                    Arc::clone(&tex_b_nir),
                ),
                scratch_band(
                    &frame_b,
                    src_b_red,
                    5,
                    256,
                    256,
                    1.0,
                    0.0,
                    Arc::clone(&tex_b_red),
                ),
            ],
            qa: None,
        }],
    };

    let mut snap_n2 = build_empty_snapshot(cam, width, height, &config);
    snap_n2.overlays.push(single_patch_layer(
        &frame_a,
        src_base,
        1,
        MIN_WARP_SEGMENTS,
        DrawOverlayTrack::Display,
        Arc::clone(&tex_base),
    ));
    snap_n2.overlays.push(DrawOverlayLayer {
        layer_id: 9101,
        opacity: 1.0,
        content: DrawOverlayContent::TemporalDiff(Box::new(diff_n2)),
    });
    let pixels_n2 = render_srgb(&mut globe, device, queue, width, height, &Arc::new(snap_n2));

    // Scratch demand for N=2 + SCL: 3x R32Float (12 B/px) + 1x R8Uint (1 B/px) = 13 B/px.
    assert_eq!(
        globe.renderer.scratch_vram_bytes(),
        (width * height * 13) as usize,
        "N=2 scalar diff with SCL must allocate exact 3x R32Float + 1x R8Uint (13 B/px)"
    );

    let tl = pixel_at(&pixels_n2, width, width / 2 - 20, height / 2 - 20);
    let tr = pixel_at(&pixels_n2, width, width / 2 + 20, height / 2 - 20);
    let bl = pixel_at(&pixels_n2, width, width / 2 - 20, height / 2 + 20);
    let br = pixel_at(&pixels_n2, width, width / 2 + 20, height / 2 + 20);
    assert!(
        !is_green_base(tl) && tl[0] > 210 && tl[1] > 210 && tl[2] > 210,
        "TL valid 0.0 dNDVI must render RdBu neutral white (not discarded to green base), got {tl:?}"
    );
    // ColorBrewer RdBu endpoints: +1.0 = deep blue #053061 (5, 48, 97),
    // -1.0 = deep crimson #67001f (103, 0, 31), 0.0 = neutral white ~#f7f7f7.
    assert!(
        !is_green_base(tr) && tr[2] > 80 && tr[2] > tr[0] + 50,
        "TR +1.0 dNDVI must render RdBu blue (#053061), got {tr:?}"
    );
    // BL Epoch A SCL=9 (in-footprint cloud) renders neutral dark slate matte over green base
    // (clearly dimmed from raw green base [0,255,0], distinct from RdBu white/red/blue).
    assert!(
        !is_green_base(bl) && bl[1] > 140 && bl[1] < 210 && bl[0] > 10 && bl[2] > 15,
        "BL Epoch A SCL=9 cloud mask must render neutral dark slate matte over green base, got {bl:?}"
    );
    assert!(
        !is_green_base(br) && br[0] > 80 && br[0] > br[2] + 50,
        "BR -1.0 dNDVI (unmasked Epoch A & no-SCL Epoch B) must render RdBu red (#67001f), got {br:?}"
    );

    // 2. N = 1 single-band passthrough diff (`formula: None`, e.g. SAR / DEM delta):
    //   Left half: A = 10.0, B = 10.0 -> diff = 0.0 (valid zero -> Grayscale mid-gray ~128 over [-10, 10])
    //   Right half: A = 2.0, B = 12.0 -> diff = +10.0 (Grayscale white ~255)
    let (src_s_a, src_s_b) = (SourceId::new(1106), SourceId::new(1107));
    let (_, tex_s_a) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        src_s_a,
        BandKey::Index(0),
        32,
        32,
        |x, _| if x < 16 { 10.0 } else { 2.0 },
    );
    let (_, tex_s_b) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        src_s_b,
        BandKey::Index(0),
        32,
        32,
        |x, _| if x < 16 { 10.0 } else { 12.0 },
    );
    let diff_n1 = DrawTemporalDiffLayer {
        expr: BandExpr::single_band().compile().expect("b0"),
        diff_sign: DiffSign::PostMinusPre,
        colormap: ColormapId::Grayscale,
        invert_colormap: false,
        stretch_min: -10.0,
        stretch_max: 10.0,
        qa_mask: DrawQaMaskConfig::default(),
        epoch_a: vec![DrawBandEpoch {
            bands: vec![scratch_band(
                &frame_a, src_s_a, 6, 512, 512, 1.0, 0.0, tex_s_a,
            )],
            qa: None,
        }],
        epoch_b: vec![DrawBandEpoch {
            bands: vec![scratch_band(
                &frame_b, src_s_b, 7, 256, 256, 1.0, 0.0, tex_s_b,
            )],
            qa: None,
        }],
    };
    let mut snap_n1 = build_empty_snapshot(cam, width, height, &config);
    snap_n1.overlays.push(single_patch_layer(
        &frame_a,
        src_base,
        1,
        MIN_WARP_SEGMENTS,
        DrawOverlayTrack::Display,
        tex_base,
    ));
    snap_n1.overlays.push(DrawOverlayLayer {
        layer_id: 9102,
        opacity: 1.0,
        content: DrawOverlayContent::TemporalDiff(Box::new(diff_n1)),
    });
    let pixels_n1 = render_srgb(&mut globe, device, queue, width, height, &Arc::new(snap_n1));
    assert_eq!(
        globe.renderer.scratch_vram_bytes(),
        (width * height * 8) as usize,
        "N=1 scalar diff without SCL must allocate exact 2x R32Float (8 B/px)"
    );
    let left_n1 = pixel_at(&pixels_n1, width, width / 2 - 20, height / 2);
    let right_n1 = pixel_at(&pixels_n1, width, width / 2 + 20, height / 2);
    assert!(
        !is_green_base(left_n1)
            && left_n1[0].abs_diff(left_n1[1]) <= 2
            && left_n1[0] > 100
            && left_n1[0] < 160,
        "N=1 valid 0.0 diff must render mid-gray (~128), got {left_n1:?}"
    );
    assert!(
        right_n1[0] > 240 && right_n1[1] > 240 && right_n1[2] > 240,
        "N=1 +10.0 diff must render white, got {right_n1:?}"
    );
}

#[test]
fn temporal_rgb_cross_fade_band_math_and_direct_display_have_zero_basemap_bleed_through() {
    let Some((device, queue)) = shared_headless_device() else {
        return;
    };

    let (width, height) = (128u32, 128u32);
    let mut globe = TestGlobe::new_srgb(device);
    let mut gpu_cache = GpuTileCache::new(16 * 1024 * 1024);

    let frame = utm37_test_frame();
    let (clat, clon) = frame.geodetic(0.5, 0.5);
    let cam = Camera::at(clat, clon, 25_000.0);
    let config = QuadtreeConfig::default();

    // Bright green base layer beneath the cross-fade layer to catch ANY
    // basemap bleed-through at t = 0.5 (if two separate 50% alpha passes were
    // drawn over green, the green channel would be >= 64!).
    let src_base = SourceId::new(1120);
    let (_, tex_base) =
        upload_overlay_tile(device, queue, &mut gpu_cache, src_base, 16, 16, |_, _| {
            [0, 255, 0, 255]
        });

    // 1. DirectDisplay cross-fade (`float_bands = 0`, `rgba_targets = 2`, 8 B/px):
    //   Epoch A: left+right opaque pure red (255, 0, 0, 255)
    //   Epoch B: left half transparent nodata (0, 0, 0, 0), right half opaque pure blue (0, 0, 255, 255)
    //   At blend_t = 0.5:
    //     - Right half (both valid): pure red<->blue blend with ZERO green bleed-through (`g < 5`)!
    //     - Left half (only A valid): graceful single-valid fade of A at 50% opacity over green base (`r > 120 && g > 120 && b < 15`)!
    let (src_da, src_db) = (SourceId::new(1121), SourceId::new(1122));
    let (_, tex_da) = upload_overlay_tile(device, queue, &mut gpu_cache, src_da, 32, 32, |_, _| {
        [255, 0, 0, 255]
    });
    let (_, tex_db) = upload_overlay_tile(device, queue, &mut gpu_cache, src_db, 32, 32, |x, _| {
        if x < 16 {
            [0, 0, 0, 0]
        } else {
            [0, 0, 255, 255]
        }
    });

    let cf_direct = DrawTemporalCrossFadeLayer {
        blend_t: 0.5,
        source: DrawTemporalCrossFadeSource::DirectDisplay {
            epoch_a: vec![DrawDisplayEpoch {
                frame: Arc::clone(&frame),
                image_width: 512,
                image_height: 512,
                segments: MIN_WARP_SEGMENTS,
                patches: vec![DrawOverlayPatch {
                    mesh_key: OverlayMeshKey {
                        source: src_da,
                        relaid: 1,
                        level: 0,
                        x: 0,
                        y: 0,
                        layout: veldmap_app::render::OverlayVertexLayout::Standard,
                    },
                    cell_rect: [0.0, 0.0, 512.0, 512.0],
                    uv_rect: [0.0, 0.0, 1.0, 1.0],
                    carrier_level: 0,
                    texture: tex_da,
                }],
            }],
            epoch_b: vec![DrawDisplayEpoch {
                frame: Arc::clone(&frame),
                image_width: 512,
                image_height: 512,
                segments: MIN_WARP_SEGMENTS,
                patches: vec![DrawOverlayPatch {
                    mesh_key: OverlayMeshKey {
                        source: src_db,
                        relaid: 2,
                        level: 0,
                        x: 0,
                        y: 0,
                        layout: veldmap_app::render::OverlayVertexLayout::Standard,
                    },
                    cell_rect: [0.0, 0.0, 512.0, 512.0],
                    uv_rect: [0.0, 0.0, 1.0, 1.0],
                    carrier_level: 0,
                    texture: tex_db,
                }],
            }],
        },
    };

    let mut snap_disp = build_empty_snapshot(cam, width, height, &config);
    snap_disp.overlays.push(single_patch_layer(
        &frame,
        src_base,
        1,
        MIN_WARP_SEGMENTS,
        DrawOverlayTrack::Display,
        Arc::clone(&tex_base),
    ));
    snap_disp.overlays.push(DrawOverlayLayer {
        layer_id: 9201,
        opacity: 1.0,
        content: DrawOverlayContent::TemporalCrossFade(Box::new(cf_direct)),
    });
    let pixels_disp = render_srgb(
        &mut globe,
        device,
        queue,
        width,
        height,
        &Arc::new(snap_disp),
    );
    assert_eq!(
        globe.renderer.scratch_vram_bytes(),
        (width * height * 8) as usize,
        "DirectDisplay cross-fade must allocate exact 2x Rgba8UnormSrgb (8 B/px) and 0 R32Float"
    );
    let disp_right = pixel_at(&pixels_disp, width, width / 2 + 20, height / 2);
    assert!(
        disp_right[0] > 160 && disp_right[1] < 5 && disp_right[2] > 160,
        "DirectDisplay cross-fade at t=0.5 must blend red+blue with ZERO green bleed-through, got {disp_right:?}"
    );
    let disp_left = pixel_at(&pixels_disp, width, width / 2 - 20, height / 2);
    assert!(
        disp_left[0] > 140 && disp_left[1] > 140 && disp_left[2] < 15,
        "DirectDisplay single-valid left half must fade Epoch A smoothly over green base, got {disp_left:?}"
    );

    // 2. BandMathRgb cross-fade (`float_bands = 3`, `needs_u8_mask = true`, `rgba_targets = 2`, 21 B/px):
    //   Epoch A: pure red (1.0, 0.0, 0.0), SCL = 4 everywhere
    //   Epoch B: pure blue (0.0, 0.0, 1.0), SCL = 9 (Cloud) on left half, 4 on right half
    //   At blend_t = 0.5:
    //     - Right half (both unmasked): red<->blue with ZERO green bleed-through (`g < 5`)!
    //     - Left half (Epoch B cloud-masked): fades Epoch A red over green base!
    let (sa_r, sa_g, sa_b, sa_scl) = (
        SourceId::new(1130),
        SourceId::new(1131),
        SourceId::new(1132),
        SourceId::new(1133),
    );
    let (sb_r, sb_g, sb_b, sb_scl) = (
        SourceId::new(1134),
        SourceId::new(1135),
        SourceId::new(1136),
        SourceId::new(1137),
    );
    let (_, tex_one) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        sa_r,
        BandKey::Index(0),
        16,
        16,
        |_, _| 1.0,
    );
    let (_, tex_zero) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        sa_g,
        BandKey::Index(0),
        16,
        16,
        |_, _| 0.0,
    );
    let (_, tex_scl_clear) =
        upload_r8u_tile(device, queue, &mut gpu_cache, sa_scl, 16, 16, |_, _| 4);
    let (_, tex_scl_half) =
        upload_r8u_tile(device, queue, &mut gpu_cache, sb_scl, 32, 32, |x, _| {
            if x < 16 { 9 } else { 4 }
        });

    let cf_bm = DrawTemporalCrossFadeLayer {
        blend_t: 0.5,
        source: DrawTemporalCrossFadeSource::BandMathRgb {
            rgb_min: [0.0; 3],
            rgb_max: [1.0; 3],
            rgb_gamma: 1.0,
            rgb_input_is_srgb: false,
            qa_mask: DrawQaMaskConfig {
                enabled: true,
                gpu_mode: 0,
                mask_bits: 1u32 << 9,
                dilate_mask_bits: 1u32 << 9,
                dilate_radius_px: 1,
            },
            epoch_a: vec![DrawBandEpoch {
                bands: vec![
                    scratch_band(&frame, sa_r, 10, 512, 512, 1.0, 0.0, Arc::clone(&tex_one)),
                    scratch_band(&frame, sa_g, 11, 512, 512, 1.0, 0.0, Arc::clone(&tex_zero)),
                    scratch_band(&frame, sa_b, 12, 512, 512, 1.0, 0.0, Arc::clone(&tex_zero)),
                ],
                qa: Some(DrawScratchMask {
                    warp: WarpPatchSet {
                        frame: Arc::clone(&frame),
                        image_width: 512,
                        image_height: 512,
                        segments: MIN_WARP_SEGMENTS,
                        patches: vec![DrawOverlayPatch {
                            mesh_key: OverlayMeshKey {
                                source: sa_scl,
                                relaid: 13,
                                level: 0,
                                x: 0,
                                y: 0,
                                layout: veldmap_app::render::OverlayVertexLayout::Standard,
                            },
                            cell_rect: [0.0, 0.0, 512.0, 512.0],
                            uv_rect: [0.0, 0.0, 1.0, 1.0],
                            carrier_level: 0,
                            texture: tex_scl_clear,
                        }],
                    },
                    nodata_value: None,
                }),
            }],
            epoch_b: vec![DrawBandEpoch {
                bands: vec![
                    scratch_band(&frame, sb_r, 14, 512, 512, 1.0, 0.0, Arc::clone(&tex_zero)),
                    scratch_band(&frame, sb_g, 15, 512, 512, 1.0, 0.0, Arc::clone(&tex_zero)),
                    scratch_band(&frame, sb_b, 16, 512, 512, 1.0, 0.0, Arc::clone(&tex_one)),
                ],
                qa: Some(DrawScratchMask {
                    warp: WarpPatchSet {
                        frame: Arc::clone(&frame),
                        image_width: 512,
                        image_height: 512,
                        segments: MIN_WARP_SEGMENTS,
                        patches: vec![DrawOverlayPatch {
                            mesh_key: OverlayMeshKey {
                                source: sb_scl,
                                relaid: 17,
                                level: 0,
                                x: 0,
                                y: 0,
                                layout: veldmap_app::render::OverlayVertexLayout::Standard,
                            },
                            cell_rect: [0.0, 0.0, 512.0, 512.0],
                            uv_rect: [0.0, 0.0, 1.0, 1.0],
                            carrier_level: 0,
                            texture: tex_scl_half,
                        }],
                    },
                    nodata_value: None,
                }),
            }],
        },
    };
    let mut snap_bm = build_empty_snapshot(cam, width, height, &config);
    snap_bm.overlays.push(single_patch_layer(
        &frame,
        src_base,
        1,
        MIN_WARP_SEGMENTS,
        DrawOverlayTrack::Display,
        tex_base,
    ));
    snap_bm.overlays.push(DrawOverlayLayer {
        layer_id: 9202,
        opacity: 1.0,
        content: DrawOverlayContent::TemporalCrossFade(Box::new(cf_bm)),
    });
    let snap_bm = Arc::new(snap_bm);
    let pixels_bm = render_srgb(&mut globe, device, queue, width, height, &snap_bm);
    assert_eq!(
        globe.renderer.scratch_vram_bytes(),
        (width * height * 21) as usize,
        "BandMathRgb cross-fade with SCL must allocate exact 3x R32Float + 1x R8Uint + 2x Rgba8 (21 B/px)"
    );
    let bm_right = pixel_at(&pixels_bm, width, width / 2 + 20, height / 2);
    assert!(
        bm_right[0] > 160 && bm_right[1] < 5 && bm_right[2] > 160,
        "BandMathRgb cross-fade at t=0.5 must have ZERO green bleed-through, got {bm_right:?}"
    );
    let bm_left = pixel_at(&pixels_bm, width, width / 2 - 20, height / 2);
    assert!(
        bm_left[0] > 140 && bm_left[1] > 140 && bm_left[2] < 15,
        "BandMathRgb cross-fade where Epoch B is SCL-masked must fade Epoch A over green base, got {bm_left:?}"
    );

    // 3. Swipe scissor clipping on TemporalCrossFade (right half only -> left half reveals pure green base).
    let pixels_swiped = render_with(
        &mut globe,
        device,
        queue,
        wgpu::TextureFormat::Rgba8UnormSrgb,
        RenderParams {
            width,
            height,
            snapshot: &snap_bm,
            swipe: Some(SwipeRenderState::between_layers(0.5, None, Some(9202))),
        },
        true,
    );
    let swiped_left = pixel_at(&pixels_swiped, width, width / 4, height / 2);
    let swiped_right = pixel_at(&pixels_swiped, width, (width * 3) / 4, height / 2);
    assert!(
        swiped_left[0] < 20 && swiped_left[1] > 235 && swiped_left[2] < 20,
        "swipe left side must reveal pure green base, got {swiped_left:?}"
    );
    assert!(
        swiped_right[0] > 160 && swiped_right[1] < 5 && swiped_right[2] > 160,
        "swipe right side must keep zero-bleed-through BandMathRgb cross-fade, got {swiped_right:?}"
    );
}

#[test]
fn temporal_diff_multi_scene_fs_reduce_discard_and_nan_clear() {
    let Some((device, queue)) = shared_headless_device() else {
        return;
    };

    let (width, height) = (128u32, 128u32);
    let mut globe = TestGlobe::new_srgb(device);
    let mut gpu_cache = GpuTileCache::new(16 * 1024 * 1024);

    let frame = utm37_test_frame();
    let (clat, clon) = frame.geodetic(0.5, 0.5);
    let cam = Camera::at(clat, clon, 25_000.0);
    let config = QuadtreeConfig::default();

    // Pure green base layer: all-discarded Epoch A pixels must retain quiet-NaN
    // (NOT 0.0) so fs_composite discards and reveals pure green [0, 255, 0]
    // rather than RdBu neutral white (~[247, 247, 247]) when Epoch B = 0.0.
    let src_base = SourceId::new(1200);
    let (_, tex_base) =
        upload_overlay_tile(device, queue, &mut gpu_cache, src_base, 16, 16, |_, _| {
            [0, 255, 0, 255]
        });
    let is_green_base = |px: [u8; 4]| px[0] < 25 && px[1] > 230 && px[2] < 25;

    let make_scl_mask = |src: SourceId, relaid: u64, tex: Arc<GpuTile>| DrawScratchMask {
        warp: WarpPatchSet {
            frame: Arc::clone(&frame),
            image_width: 512,
            image_height: 512,
            segments: MIN_WARP_SEGMENTS,
            patches: vec![DrawOverlayPatch {
                mesh_key: OverlayMeshKey {
                    source: src,
                    relaid,
                    level: 0,
                    x: 0,
                    y: 0,
                    layout: veldmap_app::render::OverlayVertexLayout::Standard,
                },
                cell_rect: [0.0, 0.0, 512.0, 512.0],
                uv_rect: [0.0, 0.0, 1.0, 1.0],
                carrier_level: 0,
                texture: tex,
            }],
        },
        nodata_value: None,
    };

    // 1. N = 1 passthrough (`formula: None`), RdBu [-1, 1], Epoch B = 0.0,
    //    Epoch A = vec![scene_1, scene_2]:
    //   - TL (x<16, y<16): Scene 1 = +1.0 (SCL=4), Scene 2 = -1.0 (SCL=9 masked -> discard;)
    //     -> preserves Scene 1 (+1.0), B - A = -1.0 -> RdBu red.
    //   - TR (x>=16, y<16): Scene 1 = +1.0 (SCL=4), Scene 2 = NaN (SCL=4 -> !res.valid -> discard;)
    //     -> preserves Scene 1 (+1.0), B - A = -1.0 -> RdBu red.
    //   - BL (x<16, y>=16): Scene 1 = +1.0 (SCL=9 masked), Scene 2 = NaN (SCL=4)
    //     -> all scenes discarded -> float_views[1] remains quiet-NaN -> green base!
    //   - BR (x>=16, y>=16): Scene 1 = +1.0 (SCL=4), Scene 2 = -1.0 (SCL=4)
    //     -> Scene 2 overwrites Scene 1 (-1.0), B - A = +1.0 -> RdBu blue.
    let (s1_val, s1_scl, s2_val, s2_scl, sb_val) = (
        SourceId::new(1201),
        SourceId::new(1202),
        SourceId::new(1203),
        SourceId::new(1204),
        SourceId::new(1205),
    );
    let (_, tex_s1_val) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        s1_val,
        BandKey::Index(0),
        32,
        32,
        |_, _| 1.0,
    );
    let (_, tex_s1_scl) = upload_r8u_tile(device, queue, &mut gpu_cache, s1_scl, 32, 32, |x, y| {
        if x < 16 && y >= 16 { 9 } else { 4 }
    });
    let (_, tex_s2_val) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        s2_val,
        BandKey::Index(0),
        32,
        32,
        |x, y| {
            if x >= 16 && y < 16 || (x < 16 && y >= 16) {
                f32::NAN
            } else {
                -1.0
            }
        },
    );
    let (_, tex_s2_scl) = upload_r8u_tile(device, queue, &mut gpu_cache, s2_scl, 32, 32, |x, y| {
        if x < 16 && y < 16 { 9 } else { 4 }
    });
    let (_, tex_sb_val) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        sb_val,
        BandKey::Index(0),
        32,
        32,
        |_, _| 0.0,
    );

    let diff_multi_n1 = DrawTemporalDiffLayer {
        expr: BandExpr::single_band().compile().expect("b0"),
        diff_sign: DiffSign::PostMinusPre,
        colormap: ColormapId::RdBu,
        invert_colormap: false,
        stretch_min: -1.0,
        stretch_max: 1.0,
        qa_mask: DrawQaMaskConfig {
            enabled: true,
            gpu_mode: 0,
            mask_bits: 1u32 << 9,
            dilate_mask_bits: 1u32 << 9,
            dilate_radius_px: 0,
        },
        epoch_a: vec![
            DrawBandEpoch {
                bands: vec![scratch_band(
                    &frame, s1_val, 1, 512, 512, 1.0, 0.0, tex_s1_val,
                )],
                qa: Some(make_scl_mask(s1_scl, 2, tex_s1_scl)),
            },
            DrawBandEpoch {
                bands: vec![scratch_band(
                    &frame, s2_val, 3, 512, 512, 1.0, 0.0, tex_s2_val,
                )],
                qa: Some(make_scl_mask(s2_scl, 4, tex_s2_scl)),
            },
        ],
        epoch_b: vec![DrawBandEpoch {
            bands: vec![scratch_band(
                &frame, sb_val, 5, 512, 512, 1.0, 0.0, tex_sb_val,
            )],
            qa: None,
        }],
    };

    let mut snap_n1 = build_empty_snapshot(cam, width, height, &config);
    snap_n1.overlays.push(single_patch_layer(
        &frame,
        src_base,
        1,
        MIN_WARP_SEGMENTS,
        DrawOverlayTrack::Display,
        Arc::clone(&tex_base),
    ));
    snap_n1.overlays.push(DrawOverlayLayer {
        layer_id: 9301,
        opacity: 1.0,
        content: DrawOverlayContent::TemporalDiff(Box::new(diff_multi_n1)),
    });
    let px_n1 = render_srgb(&mut globe, device, queue, width, height, &Arc::new(snap_n1));

    let tl = pixel_at(&px_n1, width, width / 2 - 20, height / 2 - 20);
    let tr = pixel_at(&px_n1, width, width / 2 + 20, height / 2 - 20);
    let bl = pixel_at(&px_n1, width, width / 2 - 20, height / 2 + 20);
    let br = pixel_at(&px_n1, width, width / 2 + 20, height / 2 + 20);
    assert!(
        !is_green_base(tl) && tl[0] > 80 && tl[0] > tl[2] + 50,
        "N=1 TL: Scene 2 SCL=9 must discard and preserve Scene 1 (+1 -> RdBu red), got {tl:?}"
    );
    assert!(
        !is_green_base(tr) && tr[0] > 80 && tr[0] > tr[2] + 50,
        "N=1 TR: Scene 2 NaN must discard and preserve Scene 1 (+1 -> RdBu red), got {tr:?}"
    );
    assert!(
        !is_green_base(bl) && bl[1] > 140 && bl[1] < 210 && bl[0] > 10 && bl[2] > 15,
        "N=1 BL: Scene 1 in-footprint SCL=9 (with Scene 2 NaN) must render neutral dark slate matte over green base, got {bl:?}"
    );
    assert!(
        !is_green_base(br) && br[2] > 80 && br[2] > br[0] + 50,
        "N=1 BR: valid Scene 2 must overwrite Scene 1 (-1 -> RdBu blue), got {br:?}"
    );

    // 2. N = 2 NormalizedDiff with mixed `scl: Some` (Scene 1) and `scl: None` (Scene 2):
    //    verifies `float_views[2]` quiet-NaN clear, `reduce_bind_group(2)`, and
    //    per-scene `BandMathReduceUniform.qa_mask_enabled` (so Scene 1's SCL=9
    //    at TR never leaks into Scene 2 which has `scl: None`).
    //   Epoch B: NIR = 0.5, Red = 0.5 -> NDVI_B = 0.0.
    //   - TL: Scene 1 NDVI=+0.5 (SCL=4), Scene 2 NIR=NaN (scl: None) -> preserves Scene 1 -> B-A = -0.5 (RdBu red).
    //   - TR: Scene 1 NDVI=+0.5 (SCL=9 masked!), Scene 2 NDVI=-0.5 (scl: None) -> Scene 2 writes -0.5 -> B-A = +0.5 (RdBu blue).
    //   - BL: Scene 1 NDVI=+0.5 (SCL=9 masked!), Scene 2 NIR=NaN (scl: None) -> quiet-NaN -> green base!
    //   - BR: Scene 1 NDVI=+0.5 (SCL=4), Scene 2 NDVI=-0.5 (scl: None) -> Scene 2 overwrites -> B-A = +0.5 (RdBu blue).
    let (n2_s1_nir, n2_s1_red, n2_s1_scl, n2_s2_nir, n2_s2_red, n2_b_nir, n2_b_red) = (
        SourceId::new(1210),
        SourceId::new(1211),
        SourceId::new(1212),
        SourceId::new(1213),
        SourceId::new(1214),
        SourceId::new(1215),
        SourceId::new(1216),
    );
    let (_, tex_n2_s1_nir) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        n2_s1_nir,
        BandKey::Index(0),
        32,
        32,
        |_, _| 0.75,
    );
    let (_, tex_n2_s1_red) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        n2_s1_red,
        BandKey::Index(0),
        32,
        32,
        |_, _| 0.25,
    );
    let (_, tex_n2_s1_scl) =
        upload_r8u_tile(device, queue, &mut gpu_cache, n2_s1_scl, 32, 32, |x, y| {
            if (x >= 16 && y < 16) || (x < 16 && y >= 16) {
                9
            } else {
                4
            }
        });
    let (_, tex_n2_s2_nir) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        n2_s2_nir,
        BandKey::Index(0),
        32,
        32,
        |x, _| if x < 16 { f32::NAN } else { 0.25 },
    );
    let (_, tex_n2_s2_red) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        n2_s2_red,
        BandKey::Index(0),
        32,
        32,
        |x, _| if x < 16 { 0.5 } else { 0.75 },
    );
    let (_, tex_n2_b_nir) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        n2_b_nir,
        BandKey::Index(0),
        32,
        32,
        |_, _| 0.5,
    );
    let (_, tex_n2_b_red) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        n2_b_red,
        BandKey::Index(0),
        32,
        32,
        |_, _| 0.5,
    );

    let diff_multi_n2 = DrawTemporalDiffLayer {
        expr: BandExpr::normalized_diff(0, 1).compile().expect("ndvi"),
        diff_sign: DiffSign::PostMinusPre,
        colormap: ColormapId::RdBu,
        invert_colormap: false,
        stretch_min: -1.0,
        stretch_max: 1.0,
        qa_mask: DrawQaMaskConfig {
            enabled: true,
            gpu_mode: 0,
            mask_bits: 1u32 << 9,
            dilate_mask_bits: 1u32 << 9,
            dilate_radius_px: 0,
        },
        epoch_a: vec![
            DrawBandEpoch {
                bands: vec![
                    scratch_band(&frame, n2_s1_nir, 10, 512, 512, 1.0, 0.0, tex_n2_s1_nir),
                    scratch_band(&frame, n2_s1_red, 11, 512, 512, 1.0, 0.0, tex_n2_s1_red),
                ],
                qa: Some(make_scl_mask(n2_s1_scl, 12, tex_n2_s1_scl)),
            },
            DrawBandEpoch {
                bands: vec![
                    scratch_band(&frame, n2_s2_nir, 13, 512, 512, 1.0, 0.0, tex_n2_s2_nir),
                    scratch_band(&frame, n2_s2_red, 14, 512, 512, 1.0, 0.0, tex_n2_s2_red),
                ],
                qa: None,
            },
        ],
        epoch_b: vec![DrawBandEpoch {
            bands: vec![
                scratch_band(&frame, n2_b_nir, 15, 512, 512, 1.0, 0.0, tex_n2_b_nir),
                scratch_band(&frame, n2_b_red, 16, 512, 512, 1.0, 0.0, tex_n2_b_red),
            ],
            qa: None,
        }],
    };

    let mut snap_n2 = build_empty_snapshot(cam, width, height, &config);
    snap_n2.overlays.push(single_patch_layer(
        &frame,
        src_base,
        1,
        MIN_WARP_SEGMENTS,
        DrawOverlayTrack::Display,
        tex_base,
    ));
    snap_n2.overlays.push(DrawOverlayLayer {
        layer_id: 9302,
        opacity: 1.0,
        content: DrawOverlayContent::TemporalDiff(Box::new(diff_multi_n2)),
    });
    let px_n2 = render_srgb(&mut globe, device, queue, width, height, &Arc::new(snap_n2));
    assert_eq!(
        globe.renderer.scratch_vram_bytes(),
        (width * height * 14) as usize,
        "N=2 multi-scene Epoch A diff with SCL must allocate exact 3x R32Float + 1x R8Uint + 1x R8Unorm Epoch A matte (14 B/px)"
    );

    let tl2 = pixel_at(&px_n2, width, width / 2 - 20, height / 2 - 20);
    let tr2 = pixel_at(&px_n2, width, width / 2 + 20, height / 2 - 20);
    let bl2 = pixel_at(&px_n2, width, width / 2 - 20, height / 2 + 20);
    let br2 = pixel_at(&px_n2, width, width / 2 + 20, height / 2 + 20);
    assert!(
        !is_green_base(tl2) && tl2[0] > tl2[2] + 30,
        "N=2 TL: Scene 2 NaN must discard and preserve Scene 1 (+0.5 -> RdBu red), got {tl2:?}"
    );
    assert!(
        !is_green_base(tr2) && tr2[2] > tr2[0] + 30,
        "N=2 TR: Scene 2 (scl: None) must ignore Scene 1's stale SCL=9 mask (-0.5 -> RdBu blue), got {tr2:?}"
    );
    assert!(
        !is_green_base(bl2) && bl2[1] > 140 && bl2[1] < 210 && bl2[0] > 10 && bl2[2] > 15,
        "N=2 BL: Scene 1 in-footprint SCL=9 (with Scene 2 NaN) must render neutral dark slate matte over green base, got {bl2:?}"
    );
    assert!(
        !is_green_base(br2) && br2[2] > br2[0] + 30,
        "N=2 BR: valid Scene 2 must overwrite Scene 1 (-0.5 -> RdBu blue), got {br2:?}"
    );
}

#[test]
fn multi_scene_band_math_display_mosaic_and_crossfade_zero_double_blend_and_cloud_hole_fallback() {
    let Some((device, queue)) = shared_headless_device() else {
        return;
    };

    let (width, height) = (128u32, 128u32);
    let mut globe = TestGlobe::new_srgb(device);
    let mut gpu_cache = GpuTileCache::new(32 * 1024 * 1024);

    let frame = utm37_test_frame();
    let (clat, clon) = frame.geodetic(0.5, 0.5);
    let cam = Camera::at(clat, clon, 25_000.0);
    let config = QuadtreeConfig::default();

    // Solid green base beneath overlays.
    let src_base = SourceId::new(1400);
    let (_, tex_base) =
        upload_overlay_tile(device, queue, &mut gpu_cache, src_base, 16, 16, |_, _| {
            [0, 255, 0, 255]
        });

    let make_scl_mask = |src: SourceId, relaid: u64, tex: Arc<GpuTile>| DrawScratchMask {
        warp: WarpPatchSet {
            frame: Arc::clone(&frame),
            image_width: 512,
            image_height: 512,
            segments: MIN_WARP_SEGMENTS,
            patches: vec![DrawOverlayPatch {
                mesh_key: OverlayMeshKey {
                    source: src,
                    relaid,
                    level: 0,
                    x: 0,
                    y: 0,
                    layout: veldmap_app::render::OverlayVertexLayout::Standard,
                },
                cell_rect: [0.0, 0.0, 512.0, 512.0],
                uv_rect: [0.0, 0.0, 1.0, 1.0],
                carrier_level: 0,
                texture: tex,
            }],
        },
        nodata_value: None,
    };

    // 1. Multi-scene BandMath (2 overlapping scenes, opacity = 0.5):
    //    Scene 1 (underneath): valid NDVI = -0.5 (RdBu deep crimson/red), no SCL.
    //    Scene 2 (on top): left half SCL = 9 (cloud -> fragment discard -> reveals Scene 1!),
    //                      right half SCL = 4 (clear), NDVI = +0.5 (RdBu deep blue).
    let (s1_nir, s1_red, s2_nir, s2_red, s2_scl) = (
        SourceId::new(1401),
        SourceId::new(1402),
        SourceId::new(1403),
        SourceId::new(1404),
        SourceId::new(1405),
    );
    let (_, t1_nir) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        s1_nir,
        BandKey::Index(0),
        32,
        32,
        |_, _| 0.25,
    );
    let (_, t1_red) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        s1_red,
        BandKey::Index(0),
        32,
        32,
        |_, _| 0.75,
    );
    let (_, t2_nir) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        s2_nir,
        BandKey::Index(0),
        32,
        32,
        |_, _| 0.75,
    );
    let (_, t2_red) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        s2_red,
        BandKey::Index(0),
        32,
        32,
        |_, _| 0.25,
    );
    let (_, t2_scl) = upload_r8u_tile(device, queue, &mut gpu_cache, s2_scl, 32, 32, |x, _| {
        if x < 16 { 9 } else { 4 }
    });

    let multi_bm = DrawBandMathLayer {
        mode: DrawBandMathMode::scalar(BandExpr::normalized_diff(0, 1).compile().expect("ndvi")),
        colormap: ColormapId::RdBu,
        invert_colormap: false,
        stretch_min: -0.5,
        stretch_max: 0.5,
        rgb_min: [0.0; 3],
        rgb_max: [1.0; 3],
        rgb_gamma: 1.0,
        rgb_input_is_srgb: false,
        qa_mask: DrawQaMaskConfig {
            enabled: true,
            gpu_mode: 0,
            mask_bits: 1u32 << 9,
            dilate_mask_bits: 1u32 << 9,
            dilate_radius_px: 0,
        },
        epochs: vec![
            DrawBandEpoch {
                bands: vec![
                    scratch_band(&frame, s1_nir, 1, 512, 512, 1.0, 0.0, Arc::clone(&t1_nir)),
                    scratch_band(&frame, s1_red, 2, 512, 512, 1.0, 0.0, Arc::clone(&t1_red)),
                ],
                qa: None,
            },
            DrawBandEpoch {
                bands: vec![
                    scratch_band(&frame, s2_nir, 3, 512, 512, 1.0, 0.0, Arc::clone(&t2_nir)),
                    scratch_band(&frame, s2_red, 4, 512, 512, 1.0, 0.0, Arc::clone(&t2_red)),
                ],
                qa: Some(make_scl_mask(s2_scl, 5, Arc::clone(&t2_scl))),
            },
        ],
    };

    // Reference single-scene BandMath at the exact same opacity = 0.5 (Scene 2 right half value).
    let single_bm = DrawBandMathLayer {
        epochs: vec![DrawBandEpoch {
            bands: vec![
                scratch_band(&frame, s2_nir, 3, 512, 512, 1.0, 0.0, Arc::clone(&t2_nir)),
                scratch_band(&frame, s2_red, 4, 512, 512, 1.0, 0.0, Arc::clone(&t2_red)),
            ],
            qa: None,
        }],
        ..multi_bm.clone()
    };

    let mut snap_single = build_empty_snapshot(cam, width, height, &config);
    snap_single.overlays.push(single_patch_layer(
        &frame,
        src_base,
        1,
        MIN_WARP_SEGMENTS,
        DrawOverlayTrack::Display,
        Arc::clone(&tex_base),
    ));
    snap_single.overlays.push(DrawOverlayLayer {
        layer_id: 9400,
        opacity: 0.5,
        content: DrawOverlayContent::BandMath(Box::new(single_bm)),
    });
    let px_single = render_srgb(
        &mut globe,
        device,
        queue,
        width,
        height,
        &Arc::new(snap_single),
    );

    let mut snap_multi = build_empty_snapshot(cam, width, height, &config);
    snap_multi.overlays.push(single_patch_layer(
        &frame,
        src_base,
        1,
        MIN_WARP_SEGMENTS,
        DrawOverlayTrack::Display,
        Arc::clone(&tex_base),
    ));
    snap_multi.overlays.push(DrawOverlayLayer {
        layer_id: 9401,
        opacity: 0.5,
        content: DrawOverlayContent::BandMath(Box::new(multi_bm)),
    });
    let px_multi = render_srgb(
        &mut globe,
        device,
        queue,
        width,
        height,
        &Arc::new(snap_multi),
    );

    // Multi-scene BandMath (2 float + 1 SCL + 1 RGBA) = 8 + 1 + 4 = 13 B/px.
    assert_eq!(
        globe.renderer.scratch_vram_bytes(),
        (width * height * 13) as usize,
        "multi-scene N=2+SCL BandMath must allocate exact 2x R32Float + 1x R8Uint + 1x Rgba8 (13 B/px)"
    );
    let left_multi = pixel_at(&px_multi, width, width / 2 - 20, height / 2);
    let right_multi = pixel_at(&px_multi, width, width / 2 + 20, height / 2);
    let right_single = pixel_at(&px_single, width, width / 2 + 20, height / 2);
    assert!(
        left_multi[0] > left_multi[2] + 30,
        "Left half: Scene 2 SCL=9 cloud must discard and fall through to Scene 1 red, got {left_multi:?}"
    );
    for c in 0..3 {
        assert!(
            right_multi[c].abs_diff(right_single[c]) <= 2,
            "Right half at opacity=0.5 must NOT double-blend (multi={right_multi:?}, single={right_single:?})"
        );
    }

    // 2. Multi-scene DisplayMosaic (2 overlapping RGBA scenes at opacity = 0.5):
    //    zero double-blending, exact 4 B/px scratch VRAM.
    let (src_d1, src_d2) = (SourceId::new(1410), SourceId::new(1411));
    let (_, tex_red) =
        upload_overlay_tile(device, queue, &mut gpu_cache, src_d1, 16, 16, |_, _| {
            [240, 0, 0, 255]
        });
    let (_, tex_blue) =
        upload_overlay_tile(device, queue, &mut gpu_cache, src_d2, 16, 16, |_, _| {
            [0, 0, 240, 255]
        });
    let make_disp = |src: SourceId, relaid: u64, tex: Arc<GpuTile>| DrawDisplayEpoch {
        frame: Arc::clone(&frame),
        image_width: 512,
        image_height: 512,
        segments: MIN_WARP_SEGMENTS,
        patches: vec![DrawOverlayPatch {
            mesh_key: OverlayMeshKey {
                source: src,
                relaid,
                level: 0,
                x: 0,
                y: 0,
                layout: veldmap_app::render::OverlayVertexLayout::Standard,
            },
            cell_rect: [0.0, 0.0, 512.0, 512.0],
            uv_rect: [0.0, 0.0, 1.0, 1.0],
            carrier_level: 0,
            texture: tex,
        }],
    };

    let mut snap_dm_single = build_empty_snapshot(cam, width, height, &config);
    snap_dm_single.overlays.push(single_patch_layer(
        &frame,
        src_base,
        1,
        MIN_WARP_SEGMENTS,
        DrawOverlayTrack::Display,
        Arc::clone(&tex_base),
    ));
    let mut single_blue = single_patch_layer(
        &frame,
        src_d2,
        2,
        MIN_WARP_SEGMENTS,
        DrawOverlayTrack::Display,
        Arc::clone(&tex_blue),
    );
    single_blue.opacity = 0.5;
    snap_dm_single.overlays.push(single_blue);
    let px_dm_single = render_srgb(
        &mut globe,
        device,
        queue,
        width,
        height,
        &Arc::new(snap_dm_single),
    );

    let mut snap_dm_multi = build_empty_snapshot(cam, width, height, &config);
    snap_dm_multi.overlays.push(single_patch_layer(
        &frame,
        src_base,
        1,
        MIN_WARP_SEGMENTS,
        DrawOverlayTrack::Display,
        Arc::clone(&tex_base),
    ));
    snap_dm_multi.overlays.push(DrawOverlayLayer {
        layer_id: 9402,
        opacity: 0.5,
        content: DrawOverlayContent::DisplayMosaic(Box::new(DrawDisplayMosaicLayer {
            scenes: vec![
                make_disp(src_d1, 1, Arc::clone(&tex_red)),
                make_disp(src_d2, 2, Arc::clone(&tex_blue)),
            ],
        })),
    });
    let px_dm_multi = render_srgb(
        &mut globe,
        device,
        queue,
        width,
        height,
        &Arc::new(snap_dm_multi),
    );
    assert_eq!(
        globe.renderer.scratch_vram_bytes(),
        (width * height * 4) as usize,
        "DisplayMosaic must allocate exact 1x Rgba8UnormSrgb (4 B/px)"
    );
    let c_multi = pixel_at(&px_dm_multi, width, width / 2, height / 2);
    let c_single = pixel_at(&px_dm_single, width, width / 2, height / 2);
    for c in 0..3 {
        assert!(
            c_multi[c].abs_diff(c_single[c]) <= 2,
            "DisplayMosaic overlap at opacity=0.5 must not double-blend: multi={c_multi:?}, single={c_single:?}"
        );
    }

    // 3. Multi-scene BandMathRgb TemporalCrossFade (2 scenes on Epoch A, 2 scenes on Epoch B):
    //    exact 21 B/px scratch VRAM (3x R32Float + 1x R8Uint + 2x Rgba8UnormSrgb) and 0% green bleed.
    let (sr, sg, sb) = (
        SourceId::new(1420),
        SourceId::new(1421),
        SourceId::new(1422),
    );
    let (_, t_one) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        sr,
        BandKey::Index(0),
        16,
        16,
        |_, _| 1.0,
    );
    let (_, t_zero) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        sg,
        BandKey::Index(0),
        16,
        16,
        |_, _| 0.0,
    );
    let (_, t_scl_clear) = upload_r8u_tile(device, queue, &mut gpu_cache, sb, 16, 16, |_, _| 4);

    let rgb_red_ep = || DrawBandEpoch {
        bands: vec![
            scratch_band(&frame, sr, 10, 512, 512, 1.0, 0.0, Arc::clone(&t_one)),
            scratch_band(&frame, sg, 11, 512, 512, 1.0, 0.0, Arc::clone(&t_zero)),
            scratch_band(&frame, sg, 12, 512, 512, 1.0, 0.0, Arc::clone(&t_zero)),
        ],
        qa: Some(make_scl_mask(sb, 13, Arc::clone(&t_scl_clear))),
    };
    let rgb_blue_ep = || DrawBandEpoch {
        bands: vec![
            scratch_band(&frame, sg, 14, 512, 512, 1.0, 0.0, Arc::clone(&t_zero)),
            scratch_band(&frame, sg, 15, 512, 512, 1.0, 0.0, Arc::clone(&t_zero)),
            scratch_band(&frame, sr, 16, 512, 512, 1.0, 0.0, Arc::clone(&t_one)),
        ],
        qa: None,
    };

    let mut snap_cf = build_empty_snapshot(cam, width, height, &config);
    snap_cf.overlays.push(single_patch_layer(
        &frame,
        src_base,
        1,
        MIN_WARP_SEGMENTS,
        DrawOverlayTrack::Display,
        Arc::clone(&tex_base),
    ));
    snap_cf.overlays.push(DrawOverlayLayer {
        layer_id: 9403,
        opacity: 1.0,
        content: DrawOverlayContent::TemporalCrossFade(Box::new(DrawTemporalCrossFadeLayer {
            blend_t: 0.5,
            source: DrawTemporalCrossFadeSource::BandMathRgb {
                rgb_min: [0.0; 3],
                rgb_max: [1.0; 3],
                rgb_gamma: 1.0,
                rgb_input_is_srgb: false,
                qa_mask: DrawQaMaskConfig {
                    enabled: true,
                    gpu_mode: 0,
                    mask_bits: 1u32 << 9,
                    dilate_mask_bits: 1u32 << 9,
                    dilate_radius_px: 0,
                },
                epoch_a: vec![rgb_red_ep(), rgb_red_ep()],
                epoch_b: vec![rgb_blue_ep(), rgb_blue_ep()],
            },
        })),
    });
    let px_cf = render_srgb(&mut globe, device, queue, width, height, &Arc::new(snap_cf));
    // 3x R32Float (12) + 1x R8Uint (1) + 2x Rgba8 (8) = 21 B/px.
    assert_eq!(
        globe.renderer.scratch_vram_bytes(),
        (width * height * 21) as usize,
        "multi-scene BandMathRgb CrossFade must allocate exact 3x R32Float + 1x R8Uint + 2x Rgba8 (21 B/px)"
    );
    let mid_cf = pixel_at(&px_cf, width, width / 2, height / 2);
    assert!(
        mid_cf[0] > 140 && mid_cf[2] > 140 && mid_cf[1] < 15,
        "50% Red<->Blue multi-scene CrossFade must blend cleanly with 0% green base bleed, got {mid_cf:?}"
    );
}

#[test]
fn temporal_diff_multi_scene_epoch_b_zero_double_blend_and_non_overlapping_sb_minus_sa_nan_clear() {
    let Some((device, queue)) = shared_headless_device() else {
        return;
    };

    let (width, height) = (128u32, 128u32);
    let mut globe = TestGlobe::new_srgb(device);
    let mut gpu_cache = GpuTileCache::new(32 * 1024 * 1024);
    let utm37 = Projection::from_epsg(32637).expect("UTM 37N");

    // Full footprint frame for base & Epoch B (x: 500_000..551_200 m).
    let frame_full = utm37_test_frame();
    // Offset Epoch A covers strictly the RIGHT half of `frame_full`
    // (x: 525_600..551_200 m) so the LEFT half is `S_B \ S_A`!
    let frame_right_half = Arc::new(
        Frame::from_pixel_affine(
            utm37,
            [100.0, 0.0, 525_600.0, 0.0, -100.0, 5_250_000.0],
            256,
            512,
        )
        .expect("right-half frame"),
    );

    let (clat, clon) = frame_full.geodetic(0.5, 0.5);
    let cam = Camera::at(clat, clon, 25_000.0);
    let config = QuadtreeConfig::default();

    let src_base = SourceId::new(1450);
    let (_, tex_base) =
        upload_overlay_tile(device, queue, &mut gpu_cache, src_base, 16, 16, |_, _| {
            [0, 255, 0, 255]
        });
    let is_green_base = |px: [u8; 4]| px[0] < 25 && px[1] > 230 && px[2] < 25;

    // Epoch A (right half only): NDVI = -0.5.
    // Epoch B (2 overlapping scenes on full frame, opacity = 0.5):
    //   Scene 1 (underneath): NDVI = +0.5, WITH SCL=9 on top half (y < 16) and SCL=4 on bottom.
    //   Scene 2 (on top): NDVI = +0.5, scl: None (must NOT inherit Scene 1's stale SCL=9!).
    // Result:
    //   - Left half (`S_B \ S_A`): Epoch A scratch must remain quiet-NaN -> discard to green base!
    //   - Right half (`S_A ∩ S_B`): dNDVI = +1.0 (RdBu blue) at opacity = 0.5 with ZERO double-blending
    //     and ZERO stale mask_view bleed on top-right!
    let (sa_nir, sa_red, sb1_nir, sb1_red, sb1_scl, sb2_nir, sb2_red) = (
        SourceId::new(1451),
        SourceId::new(1452),
        SourceId::new(1453),
        SourceId::new(1454),
        SourceId::new(1455),
        SourceId::new(1456),
        SourceId::new(1457),
    );
    let (_, ta_nir) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        sa_nir,
        BandKey::Index(0),
        32,
        32,
        |_, _| 0.25,
    );
    let (_, ta_red) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        sa_red,
        BandKey::Index(0),
        32,
        32,
        |_, _| 0.75,
    );
    let (_, tb1_nir) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        sb1_nir,
        BandKey::Index(0),
        32,
        32,
        |_, _| 0.75,
    );
    let (_, tb1_red) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        sb1_red,
        BandKey::Index(0),
        32,
        32,
        |_, _| 0.25,
    );
    let (_, tb1_scl) = upload_r8u_tile(device, queue, &mut gpu_cache, sb1_scl, 32, 32, |_, y| {
        if y < 16 { 9 } else { 4 }
    });
    let (_, tb2_nir) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        sb2_nir,
        BandKey::Index(0),
        32,
        32,
        |_, _| 0.75,
    );
    let (_, tb2_red) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        sb2_red,
        BandKey::Index(0),
        32,
        32,
        |_, _| 0.25,
    );

    let scl_mask = DrawScratchMask {
        warp: WarpPatchSet {
            frame: Arc::clone(&frame_full),
            image_width: 512,
            image_height: 512,
            segments: MIN_WARP_SEGMENTS,
            patches: vec![DrawOverlayPatch {
                mesh_key: OverlayMeshKey {
                    source: sb1_scl,
                    relaid: 5,
                    level: 0,
                    x: 0,
                    y: 0,
                    layout: veldmap_app::render::OverlayVertexLayout::Standard,
                },
                cell_rect: [0.0, 0.0, 512.0, 512.0],
                uv_rect: [0.0, 0.0, 1.0, 1.0],
                carrier_level: 0,
                texture: Arc::clone(&tb1_scl),
            }],
        },
        nodata_value: None,
    };

    let epoch_a_single = vec![DrawBandEpoch {
        bands: vec![
            scratch_band(
                &frame_right_half,
                sa_nir,
                1,
                256,
                512,
                1.0,
                0.0,
                Arc::clone(&ta_nir),
            ),
            scratch_band(
                &frame_right_half,
                sa_red,
                2,
                256,
                512,
                1.0,
                0.0,
                Arc::clone(&ta_red),
            ),
        ],
        qa: None,
    }];

    // Single-scene Epoch B reference at opacity = 0.5.
    let diff_single_b = DrawTemporalDiffLayer {
        expr: BandExpr::normalized_diff(0, 1).compile().expect("ndvi"),
        diff_sign: DiffSign::PostMinusPre,
        colormap: ColormapId::RdBu,
        invert_colormap: false,
        stretch_min: -1.0,
        stretch_max: 1.0,
        qa_mask: DrawQaMaskConfig {
            enabled: true,
            gpu_mode: 0,
            mask_bits: 1u32 << 9,
            dilate_mask_bits: 1u32 << 9,
            dilate_radius_px: 0,
        },
        epoch_a: epoch_a_single.clone(),
        epoch_b: vec![DrawBandEpoch {
            bands: vec![
                scratch_band(
                    &frame_full,
                    sb2_nir,
                    6,
                    512,
                    512,
                    1.0,
                    0.0,
                    Arc::clone(&tb2_nir),
                ),
                scratch_band(
                    &frame_full,
                    sb2_red,
                    7,
                    512,
                    512,
                    1.0,
                    0.0,
                    Arc::clone(&tb2_red),
                ),
            ],
            qa: None,
        }],
    };
    let mut snap_ref = build_empty_snapshot(cam, width, height, &config);
    snap_ref.overlays.push(single_patch_layer(
        &frame_full,
        src_base,
        1,
        MIN_WARP_SEGMENTS,
        DrawOverlayTrack::Display,
        Arc::clone(&tex_base),
    ));
    snap_ref.overlays.push(DrawOverlayLayer {
        layer_id: 9450,
        opacity: 0.5,
        content: DrawOverlayContent::TemporalDiff(Box::new(diff_single_b)),
    });
    let px_ref = render_srgb(
        &mut globe,
        device,
        queue,
        width,
        height,
        &Arc::new(snap_ref),
    );

    // Multi-scene Epoch B (2 overlapping scenes: Scene 1 with SCL=9 on top, Scene 2 with scl=None).
    let diff_multi_b = DrawTemporalDiffLayer {
        expr: BandExpr::normalized_diff(0, 1).compile().expect("ndvi"),
        diff_sign: DiffSign::PostMinusPre,
        colormap: ColormapId::RdBu,
        invert_colormap: false,
        stretch_min: -1.0,
        stretch_max: 1.0,
        qa_mask: DrawQaMaskConfig {
            enabled: true,
            gpu_mode: 0,
            mask_bits: 1u32 << 9,
            dilate_mask_bits: 1u32 << 9,
            dilate_radius_px: 0,
        },
        epoch_a: epoch_a_single,
        epoch_b: vec![
            DrawBandEpoch {
                bands: vec![
                    scratch_band(
                        &frame_full,
                        sb1_nir,
                        3,
                        512,
                        512,
                        1.0,
                        0.0,
                        Arc::clone(&tb1_nir),
                    ),
                    scratch_band(
                        &frame_full,
                        sb1_red,
                        4,
                        512,
                        512,
                        1.0,
                        0.0,
                        Arc::clone(&tb1_red),
                    ),
                ],
                qa: Some(scl_mask),
            },
            DrawBandEpoch {
                bands: vec![
                    scratch_band(
                        &frame_full,
                        sb2_nir,
                        6,
                        512,
                        512,
                        1.0,
                        0.0,
                        Arc::clone(&tb2_nir),
                    ),
                    scratch_band(
                        &frame_full,
                        sb2_red,
                        7,
                        512,
                        512,
                        1.0,
                        0.0,
                        Arc::clone(&tb2_red),
                    ),
                ],
                qa: None,
            },
        ],
    };
    let mut snap_multi = build_empty_snapshot(cam, width, height, &config);
    snap_multi.overlays.push(single_patch_layer(
        &frame_full,
        src_base,
        1,
        MIN_WARP_SEGMENTS,
        DrawOverlayTrack::Display,
        tex_base,
    ));
    snap_multi.overlays.push(DrawOverlayLayer {
        layer_id: 9451,
        opacity: 0.5,
        content: DrawOverlayContent::TemporalDiff(Box::new(diff_multi_b)),
    });
    let px_multi = render_srgb(
        &mut globe,
        device,
        queue,
        width,
        height,
        &Arc::new(snap_multi),
    );

    // Scratch demand: 3x R32Float (12) + 1x R8Uint (1) + 1x Rgba8 (4) = 17 B/px.
    assert_eq!(
        globe.renderer.scratch_vram_bytes(),
        (width * height * 17) as usize,
        "multi-scene Epoch B N=2+SCL TemporalDiff must allocate exact 3x R32Float + 1x R8Uint + 1x Rgba8 (17 B/px)"
    );

    // 1. Left half (`S_B \ S_A`): must remain quiet-NaN and reveal pure green base (never finite 0.0!).
    let sb_minus_sa = pixel_at(&px_multi, width, width / 2 - 20, height / 2);
    assert!(
        is_green_base(sb_minus_sa),
        "S_B \\ S_A pixel outside Epoch A must discard cleanly to green base, got {sb_minus_sa:?}"
    );

    // 2. Top-right (`S_A ∩ S_B`, where Scene 1 had SCL=9 and Scene 2 has scl=None):
    //    must match single-scene reference at opacity=0.5 (no stale mask bleed, no double-blending!).
    let tr_multi = pixel_at(&px_multi, width, width / 2 + 20, height / 2 - 20);
    let tr_ref = pixel_at(&px_ref, width, width / 2 + 20, height / 2 - 20);
    assert!(
        !is_green_base(tr_multi),
        "Top-right Scene 2 (scl=None) must not inherit Scene 1's stale SCL=9 mask, got {tr_multi:?}"
    );
    for c in 0..3 {
        assert!(
            tr_multi[c].abs_diff(tr_ref[c]) <= 2,
            "Multi-scene Epoch B at opacity=0.5 must not double-blend (multi={tr_multi:?}, ref={tr_ref:?})"
        );
    }
}

#[test]
fn temporal_diff_pre_minus_post_dnbr_flips_sign() {
    let Some((device, queue)) = shared_headless_device() else {
        return;
    };

    let (width, height) = (96u32, 96u32);
    let mut globe = TestGlobe::new_srgb(device);
    let mut gpu_cache = GpuTileCache::new(16 * 1024 * 1024);

    let frame = utm37_test_frame();
    let (clat, clon) = frame.geodetic(0.5, 0.5);
    let cam = Camera::at(clat, clon, 25_000.0);
    let config = QuadtreeConfig::default();

    // Epoch A (Pre-fire): NIR=0.75, SWIR2=0.25 -> NBR_A = +0.5
    // Epoch B (Post-fire): NIR=0.25, SWIR2=0.75 -> NBR_B = -0.5
    // PostMinusPre (B - A) = -1.0 (RdBu low = red)
    // PreMinusPost (A - B, dNBR) = +1.0 (RdBu high = blue)
    let (sa_nir, sa_swir, sb_nir, sb_swir) = (
        SourceId::new(1991),
        SourceId::new(1992),
        SourceId::new(1993),
        SourceId::new(1994),
    );
    let (_, ta_nir) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        sa_nir,
        BandKey::Index(0),
        16,
        16,
        |_, _| 0.75,
    );
    let (_, ta_swir) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        sa_swir,
        BandKey::Index(0),
        16,
        16,
        |_, _| 0.25,
    );
    let (_, tb_nir) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        sb_nir,
        BandKey::Index(0),
        16,
        16,
        |_, _| 0.25,
    );
    let (_, tb_swir) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        sb_swir,
        BandKey::Index(0),
        16,
        16,
        |_, _| 0.75,
    );

    let nbr_expr = BandExpr::normalized_diff(0, 1).compile().expect("nbr");
    let render_with_sign = |globe: &mut TestGlobe, sign: DiffSign| {
        let mut snap = build_empty_snapshot(cam, width, height, &config);
        snap.overlays.push(DrawOverlayLayer {
            layer_id: 9910,
            opacity: 1.0,
            content: DrawOverlayContent::TemporalDiff(Box::new(DrawTemporalDiffLayer {
                expr: nbr_expr,
                diff_sign: sign,
                colormap: ColormapId::RdBu,
                invert_colormap: false,
                stretch_min: -1.0,
                stretch_max: 1.0,
                qa_mask: DrawQaMaskConfig::default(),
                epoch_a: vec![DrawBandEpoch {
                    bands: vec![
                        scratch_band(&frame, sa_nir, 1, 512, 512, 1.0, 0.0, Arc::clone(&ta_nir)),
                        scratch_band(&frame, sa_swir, 2, 512, 512, 1.0, 0.0, Arc::clone(&ta_swir)),
                    ],
                    qa: None,
                }],
                epoch_b: vec![DrawBandEpoch {
                    bands: vec![
                        scratch_band(&frame, sb_nir, 3, 512, 512, 1.0, 0.0, Arc::clone(&tb_nir)),
                        scratch_band(&frame, sb_swir, 4, 512, 512, 1.0, 0.0, Arc::clone(&tb_swir)),
                    ],
                    qa: None,
                }],
            })),
        });
        let px = render_srgb(globe, device, queue, width, height, &Arc::new(snap));
        pixel_at(&px, width, width / 2, height / 2)
    };

    let post_minus_pre = render_with_sign(&mut globe, DiffSign::PostMinusPre);
    let pre_minus_post = render_with_sign(&mut globe, DiffSign::PreMinusPost);

    assert!(
        post_minus_pre[0] > post_minus_pre[2] + 50,
        "PostMinusPre (B - A = -1.0) must map to RdBu red, got {post_minus_pre:?}"
    );
    assert!(
        pre_minus_post[2] > pre_minus_post[0] + 50,
        "PreMinusPost (A - B = +1.0, dNBR) must map to RdBu blue, got {pre_minus_post:?}"
    );
}

#[test]
fn temporal_diff_multi_scene_epoch_a_qa_matte_across_overlapping_mgrs_and_partial_swaths() {
    let Some((device, queue)) = shared_headless_device() else {
        return;
    };

    let (width, height) = (160u32, 160u32);
    let mut globe = TestGlobe::new_srgb(device);
    let mut gpu_cache = GpuTileCache::new(32 * 1024 * 1024);

    // Build full viewport frame and two overlapping MGRS frames (`frame_west`
    // covers left 65%, `frame_east` covers right 65%, overlapping across the
    // center 30% so their screen scissors intersect).
    let proj = Projection::from_epsg(32637).expect("utm37");
    let frame_full = Arc::new(
        Frame::from_pixel_affine(
            proj.clone(),
            [20.0, 0.0, 500_000.0, 0.0, -20.0, 5_200_000.0],
            512,
            512,
        )
        .expect("frame_full"),
    );
    let frame_west = Arc::new(
        Frame::from_pixel_affine(
            proj.clone(),
            [20.0, 0.0, 500_000.0, 0.0, -20.0, 5_200_000.0],
            332,
            512,
        )
        .expect("frame_west"),
    );
    let frame_east = Arc::new(
        Frame::from_pixel_affine(
            proj,
            [20.0, 0.0, 503_600.0, 0.0, -20.0, 5_200_000.0],
            332,
            512,
        )
        .expect("frame_east"),
    );

    let (clat, clon) = frame_full.geodetic(0.5, 0.5);
    let cam = Camera::at(clat, clon, 18_000.0);
    let config = QuadtreeConfig::default();

    let src_base = SourceId::new(1400);
    let (_, tex_base) =
        upload_overlay_tile(device, queue, &mut gpu_cache, src_base, 16, 16, |_, _| {
            [0, 255, 0, 255]
        });
    let is_green_base = |px: [u8; 4]| px[0] < 25 && px[1] > 230 && px[2] < 25;
    let is_slate_matte_over_green =
        |px: [u8; 4]| !is_green_base(px) && px[1] > 140 && px[1] < 210 && px[0] > 10 && px[2] > 15;

    let make_scl_mask =
        |frame: &Arc<Frame>, img_w: u32, src: SourceId, relaid: u64, tex: Arc<GpuTile>| {
            DrawScratchMask {
                warp: WarpPatchSet {
                    frame: Arc::clone(frame),
                    image_width: img_w,
                    image_height: 512,
                    segments: MIN_WARP_SEGMENTS,
                    patches: vec![DrawOverlayPatch {
                        mesh_key: OverlayMeshKey {
                            source: src,
                            relaid,
                            level: 0,
                            x: 0,
                            y: 0,
                            layout: veldmap_app::render::OverlayVertexLayout::Standard,
                        },
                        cell_rect: [0.0, 0.0, f64::from(img_w), 512.0],
                        uv_rect: [0.0, 0.0, 1.0, 1.0],
                        carrier_level: 0,
                        texture: tex,
                    }],
                },
                nodata_value: None,
            }
        };

    // Scene 1 (West MGRS): NDVI = +0.5 (NIR=0.75, Red=0.25), SCL=4 on top, SCL=9 on bottom.
    // Scene 2 (East MGRS, overlapping West): NDVI = -0.5 (NIR=0.25, Red=0.75),
    //   - top half (`y < 16`): SCL = 9 (Cloud) everywhere (both overlap & East-only!)
    //   - bottom-left (`x < 16 && y >= 16`, overlap zone): SCL = 4 (Clear -> overrides Scene 1's cloud!)
    //   - bottom-right (`x >= 16 && y >= 16`, East-only): SCL = 0 (Swath NoData -> transparent!)
    let (s1_nir, s1_red, s1_scl) = (
        SourceId::new(1401),
        SourceId::new(1402),
        SourceId::new(1403),
    );
    let (s2_nir, s2_red, s2_scl) = (
        SourceId::new(1404),
        SourceId::new(1405),
        SourceId::new(1406),
    );
    let (sb_nir, sb_red, sb2_nir, sb2_red) = (
        SourceId::new(1407),
        SourceId::new(1408),
        SourceId::new(1409),
        SourceId::new(1410),
    );

    let (_, t_075) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        s1_nir,
        BandKey::Index(0),
        32,
        32,
        |_, _| 0.75,
    );
    let (_, t_025) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        s1_red,
        BandKey::Index(0),
        32,
        32,
        |_, _| 0.25,
    );
    let (_, t_s1_scl) = upload_r8u_tile(device, queue, &mut gpu_cache, s1_scl, 32, 32, |_, y| {
        if y < 16 { 4 } else { 9 }
    });
    let (_, t_s2_scl) = upload_r8u_tile(device, queue, &mut gpu_cache, s2_scl, 32, 32, |x, y| {
        if y < 16 {
            9
        } else if x < 16 {
            4
        } else {
            0
        }
    });
    let (_, t_050) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        sb_nir,
        BandKey::Index(0),
        32,
        32,
        |_, _| 0.50,
    );
    // Epoch B partial-valid scene (NIR valid, Red NaN on East-only top half) for Minor #7 check.
    let (_, t_nan_red) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        sb2_red,
        BandKey::Index(0),
        32,
        32,
        |x, y| if x >= 24 && y < 16 { f32::NAN } else { 0.50 },
    );

    let qa_cfg = DrawQaMaskConfig {
        enabled: true,
        gpu_mode: 0,
        mask_bits: (1u32 << 0) | (1u32 << 9),
        dilate_mask_bits: 1u32 << 9,
        dilate_radius_px: 0,
    };

    let epoch_a_scenes = vec![
        DrawBandEpoch {
            bands: vec![
                scratch_band(
                    &frame_west,
                    s1_nir,
                    1,
                    332,
                    512,
                    1.0,
                    0.0,
                    Arc::clone(&t_075),
                ),
                scratch_band(
                    &frame_west,
                    s1_red,
                    2,
                    332,
                    512,
                    1.0,
                    0.0,
                    Arc::clone(&t_025),
                ),
            ],
            qa: Some(make_scl_mask(&frame_west, 332, s1_scl, 3, t_s1_scl)),
        },
        DrawBandEpoch {
            bands: vec![
                scratch_band(
                    &frame_east,
                    s2_nir,
                    4,
                    332,
                    512,
                    1.0,
                    0.0,
                    Arc::clone(&t_025),
                ),
                scratch_band(
                    &frame_east,
                    s2_red,
                    5,
                    332,
                    512,
                    1.0,
                    0.0,
                    Arc::clone(&t_075),
                ),
            ],
            qa: Some(make_scl_mask(&frame_east, 332, s2_scl, 6, t_s2_scl)),
        },
    ];

    // 1. Multi-scene overlapping Epoch A + single-scene Epoch B (`fs_composite` path):
    let diff_single_b = DrawTemporalDiffLayer {
        expr: BandExpr::normalized_diff(0, 1).compile().expect("ndvi"),
        diff_sign: DiffSign::PostMinusPre,
        colormap: ColormapId::RdBu,
        invert_colormap: false,
        stretch_min: -1.0,
        stretch_max: 1.0,
        qa_mask: qa_cfg,
        epoch_a: epoch_a_scenes.clone(),
        epoch_b: vec![DrawBandEpoch {
            bands: vec![
                scratch_band(
                    &frame_full,
                    sb_nir,
                    7,
                    512,
                    512,
                    1.0,
                    0.0,
                    Arc::clone(&t_050),
                ),
                scratch_band(
                    &frame_full,
                    sb_red,
                    8,
                    512,
                    512,
                    1.0,
                    0.0,
                    Arc::clone(&t_050),
                ),
            ],
            qa: None,
        }],
    };
    let mut snap1 = build_empty_snapshot(cam, width, height, &config);
    snap1.overlays.push(single_patch_layer(
        &frame_full,
        src_base,
        1,
        MIN_WARP_SEGMENTS,
        DrawOverlayTrack::Display,
        Arc::clone(&tex_base),
    ));
    snap1.overlays.push(DrawOverlayLayer {
        layer_id: 9401,
        opacity: 1.0,
        content: DrawOverlayContent::TemporalDiff(Box::new(diff_single_b)),
    });
    let px1 = render_srgb(&mut globe, device, queue, width, height, &Arc::new(snap1));
    assert_eq!(
        globe.renderer.scratch_vram_bytes(),
        (width * height * 14) as usize,
        "multi-scene Epoch A with QA must allocate 3x R32Float + 1x R8Uint + 1x R8Unorm (14 B/px)"
    );

    let px_west_top = pixel_at(&px1, width, width / 2 - 36, height / 2 - 20);
    let px_overlap_top = pixel_at(&px1, width, width / 2, height / 2 - 20);
    let px_overlap_bot = pixel_at(&px1, width, width / 2, height / 2 + 20);
    let px_east_top = pixel_at(&px1, width, width / 2 + 36, height / 2 - 20);
    let px_east_bot = pixel_at(&px1, width, width / 2 + 36, height / 2 + 20);

    assert!(
        !is_green_base(px_west_top) && px_west_top[0] > px_west_top[2] + 30,
        "West-only clear Scene 1 (+0.5 -> B-A=-0.5 RdBu red), got {px_west_top:?}"
    );
    assert!(
        !is_green_base(px_overlap_top) && px_overlap_top[0] > px_overlap_top[2] + 30,
        "Overlap top: Scene 2 SCL=9 must NOT overwrite clear Scene 1 (+0.5 -> RdBu red), got {px_overlap_top:?}"
    );
    assert!(
        !is_green_base(px_overlap_bot) && px_overlap_bot[2] > px_overlap_bot[0] + 30,
        "Overlap bottom: clear Scene 2 (-0.5) must win over Scene 1 SCL=9 (RdBu blue), got {px_overlap_bot:?}"
    );
    assert!(
        is_slate_matte_over_green(px_east_top),
        "East-only top: secondary overlapping MGRS Scene 2 SCL=9 MUST preserve neutral dark slate QA matte, got {px_east_top:?}"
    );
    assert!(
        is_green_base(px_east_bot),
        "East-only bottom: Scene 2 SCL=0 swath NoData must discard cleanly to green base, got {px_east_bot:?}"
    );

    // 2. Multi-scene overlapping Epoch A + multi-scene Epoch B (`fs_composite_qa_matte` + `scratch_present`):
    //    - East-only top (where Epoch B is valid clear NDVI=0.0): preserves slate QA matte!
    //    - Far-East top where Epoch B has NIR valid & Red=NaN (invalid `eval_band_expr` on clear Epoch B):
    //      `fs_composite_qa_matte` MUST evaluate `eval_band_expr` and discard cleanly to green base (Minor #7)!
    let diff_multi_b = DrawTemporalDiffLayer {
        expr: BandExpr::normalized_diff(0, 1).compile().expect("ndvi"),
        diff_sign: DiffSign::PostMinusPre,
        colormap: ColormapId::RdBu,
        invert_colormap: false,
        stretch_min: -1.0,
        stretch_max: 1.0,
        qa_mask: qa_cfg,
        epoch_a: epoch_a_scenes,
        epoch_b: vec![
            DrawBandEpoch {
                bands: vec![
                    scratch_band(
                        &frame_west,
                        sb_nir,
                        9,
                        332,
                        512,
                        1.0,
                        0.0,
                        Arc::clone(&t_050),
                    ),
                    scratch_band(
                        &frame_west,
                        sb_red,
                        10,
                        332,
                        512,
                        1.0,
                        0.0,
                        Arc::clone(&t_050),
                    ),
                ],
                qa: None,
            },
            DrawBandEpoch {
                bands: vec![
                    scratch_band(
                        &frame_east,
                        sb2_nir,
                        11,
                        332,
                        512,
                        1.0,
                        0.0,
                        Arc::clone(&t_050),
                    ),
                    scratch_band(&frame_east, sb2_red, 12, 332, 512, 1.0, 0.0, t_nan_red),
                ],
                qa: None,
            },
        ],
    };
    let mut snap2 = build_empty_snapshot(cam, width, height, &config);
    snap2.overlays.push(single_patch_layer(
        &frame_full,
        src_base,
        1,
        MIN_WARP_SEGMENTS,
        DrawOverlayTrack::Display,
        tex_base,
    ));
    snap2.overlays.push(DrawOverlayLayer {
        layer_id: 9402,
        opacity: 1.0,
        content: DrawOverlayContent::TemporalDiff(Box::new(diff_multi_b)),
    });
    let px2 = render_srgb(&mut globe, device, queue, width, height, &Arc::new(snap2));
    assert_eq!(
        globe.renderer.scratch_vram_bytes(),
        (width * height * 18) as usize,
        "multi-scene Epoch A (QA) + multi-scene Epoch B must allocate 14 + 4 Rgba8 = 18 B/px"
    );

    // At x = width/2 + 24 (`u ≈ 0.72` on frame_full, `u_east ≈ 0.57`, where Red = 0.50 valid):
    // Epoch A is East-only SCL=9 Cloud, Epoch B is valid clear -> slate QA matte!
    let px2_east_valid_b = pixel_at(&px2, width, width / 2 + 24, height / 2 - 20);
    assert!(
        is_slate_matte_over_green(px2_east_valid_b),
        "Multi-scene Epoch B bake must preserve Epoch A East-only SCL=9 slate QA matte, got {px2_east_valid_b:?}"
    );
    // At x = width/2 + 44 (`u_east >= 0.75`, where Epoch B Red = NaN so `eval_band_expr` is invalid):
    // `fs_composite_qa_matte` must NOT stamp a matte where Epoch B's expression cannot evaluate!
    let px2_east_invalid_b = pixel_at(&px2, width, width / 2 + 44, height / 2 - 20);
    assert!(
        is_green_base(px2_east_invalid_b),
        "Multi-scene Epoch B clear pixel with invalid BandExpr (Red=NaN) must discard cleanly instead of stamping QA matte, got {px2_east_invalid_b:?}"
    );
}

#[test]
fn temporal_scalar_ndvi_cross_fade_renders_zero_bleed_qa_matte_and_opacity() {
    let Some((device, queue)) = shared_headless_device() else {
        return;
    };

    let (width, height) = (128u32, 128u32);
    let mut globe = TestGlobe::new_srgb(device);
    let mut gpu_cache = GpuTileCache::new(16 * 1024 * 1024);

    let frame = utm37_test_frame();
    let (clat, clon) = frame.geodetic(0.5, 0.5);
    let cam = Camera::at(clat, clon, 25_000.0);
    let config = QuadtreeConfig::default();

    // Solid bright blue base (`[0, 0, 255, 255]`) beneath RdYlGn NDVI CrossFade:
    // RdYlGn endpoints have very low blue (< 65), so ANY basemap bleed-through at
    // `blend_t = 0.5, opacity = 1.0` would immediately spike the blue channel!
    let src_base = SourceId::new(1500);
    let (_, tex_base) =
        upload_overlay_tile(device, queue, &mut gpu_cache, src_base, 16, 16, |_, _| {
            [0, 0, 255, 255]
        });

    let (sa_nir, sa_red, sa_scl) = (
        SourceId::new(1501),
        SourceId::new(1502),
        SourceId::new(1503),
    );
    let (sb_nir, sb_red, sb_scl) = (
        SourceId::new(1504),
        SourceId::new(1505),
        SourceId::new(1506),
    );
    let (_, tex_lo) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        sa_nir,
        BandKey::Index(0),
        16,
        16,
        |_, _| 0.1,
    );
    let (_, tex_hi) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        sa_red,
        BandKey::Index(0),
        16,
        16,
        |_, _| 0.9,
    );
    let (_, tex_scl_half) =
        upload_r8u_tile(device, queue, &mut gpu_cache, sa_scl, 32, 32, |x, _| {
            if x < 16 { 9 } else { 4 }
        });

    let make_qa = |src: SourceId, relaid: u64| DrawScratchMask {
        warp: WarpPatchSet {
            frame: Arc::clone(&frame),
            image_width: 512,
            image_height: 512,
            segments: MIN_WARP_SEGMENTS,
            patches: vec![DrawOverlayPatch {
                mesh_key: OverlayMeshKey {
                    source: src,
                    relaid,
                    level: 0,
                    x: 0,
                    y: 0,
                    layout: veldmap_app::render::OverlayVertexLayout::Standard,
                },
                cell_rect: [0.0, 0.0, 512.0, 512.0],
                uv_rect: [0.0, 0.0, 1.0, 1.0],
                carrier_level: 0,
                texture: Arc::clone(&tex_scl_half),
            }],
        },
        nodata_value: None,
    };

    let render_case = |globe: &mut TestGlobe, blend_t: f32, opacity: f32| {
        let cf = DrawTemporalCrossFadeLayer {
            blend_t,
            source: DrawTemporalCrossFadeSource::BandMathScalar {
                expr: Box::new(BandExpr::normalized_diff(0, 1).compile().expect("ndvi")),
                colormap: ColormapId::RdYlGn,
                invert_colormap: false,
                stretch_min: -1.0,
                stretch_max: 1.0,
                qa_mask: DrawQaMaskConfig {
                    enabled: true,
                    gpu_mode: 0,
                    mask_bits: 1u32 << 9,
                    dilate_mask_bits: 1u32 << 9,
                    dilate_radius_px: 0,
                },
                // Epoch A: NIR=0.1, Red=0.9 -> NDVI = -0.8 (RdYlGn red)
                epoch_a: vec![DrawBandEpoch {
                    bands: vec![
                        scratch_band(&frame, sa_nir, 1, 512, 512, 1.0, 0.0, Arc::clone(&tex_lo)),
                        scratch_band(&frame, sa_red, 2, 512, 512, 1.0, 0.0, Arc::clone(&tex_hi)),
                    ],
                    qa: Some(make_qa(sa_scl, 3)),
                }],
                // Epoch B: NIR=0.9, Red=0.1 -> NDVI = +0.8 (RdYlGn green)
                epoch_b: vec![DrawBandEpoch {
                    bands: vec![
                        scratch_band(&frame, sb_nir, 4, 512, 512, 1.0, 0.0, Arc::clone(&tex_hi)),
                        scratch_band(&frame, sb_red, 5, 512, 512, 1.0, 0.0, Arc::clone(&tex_lo)),
                    ],
                    qa: Some(make_qa(sb_scl, 6)),
                }],
            },
        };
        let mut snap = build_empty_snapshot(cam, width, height, &config);
        snap.overlays.push(single_patch_layer(
            &frame,
            src_base,
            1,
            MIN_WARP_SEGMENTS,
            DrawOverlayTrack::Display,
            Arc::clone(&tex_base),
        ));
        snap.overlays.push(DrawOverlayLayer {
            layer_id: 9501,
            opacity,
            content: DrawOverlayContent::TemporalCrossFade(Box::new(cf)),
        });
        render_srgb(globe, device, queue, width, height, &Arc::new(snap))
    };

    // 1. blend_t = 0.0 -> pure Epoch A (RdYlGn red on right clear half; QA slate matte on left masked half).
    let px_a = render_case(&mut globe, 0.0, 1.0);
    assert_eq!(
        globe.renderer.scratch_vram_bytes(),
        (width * height * 17) as usize,
        "2-band scalar NDVI CrossFade with SCL must allocate exact 2x R32Float + 1x R8Uint + 2x Rgba8 (17 B/px)"
    );
    let right_a = pixel_at(&px_a, width, width / 2 + 20, height / 2);
    let left_a_masked = pixel_at(&px_a, width, width / 2 - 20, height / 2);
    assert!(
        right_a[0] > 160 && right_a[1] < 90 && right_a[2] < 80,
        "blend_t=0.0 must render Epoch A RdYlGn red, got {right_a:?}"
    );
    // QA slate matte (alpha 0.58) composited over blue [0, 0, 255] dims blue cleanly (~160..210) with slight slate R/G.
    assert!(
        left_a_masked[2] > 130 && left_a_masked[2] < 220 && left_a_masked[0] > 10,
        "QA-masked scalar CrossFade pixel must decode dark slate matte over blue base, got {left_a_masked:?}"
    );

    // 2. blend_t = 1.0 -> pure Epoch B (RdYlGn green on right clear half).
    let px_b = render_case(&mut globe, 1.0, 1.0);
    let right_b = pixel_at(&px_b, width, width / 2 + 20, height / 2);
    assert!(
        right_b[1] > 110 && right_b[0] < 60 && right_b[2] < 90,
        "blend_t=1.0 must render Epoch B RdYlGn green, got {right_b:?}"
    );

    // 3. blend_t = 0.5, opacity = 1.0 -> 0% blue basemap bleed-through, smooth red+green blend.
    let px_mid = render_case(&mut globe, 0.5, 1.0);
    let right_mid = pixel_at(&px_mid, width, width / 2 + 20, height / 2);
    let left_mid_masked = pixel_at(&px_mid, width, width / 2 - 20, height / 2);
    assert!(
        right_mid[2] < 85 && right_mid[0] > 100 && right_mid[1] > 80,
        "blend_t=0.5 opacity=1.0 must blend Epoch A & B with 0% blue basemap bleed-through, got {right_mid:?}"
    );
    assert!(
        (i16::from(left_mid_masked[2]) - i16::from(left_a_masked[2])).abs() <= 4,
        "QA-masked pixels on both epochs must remain stable slate matte at blend_t=0.5: a={left_a_masked:?}, mid={left_mid_masked:?}"
    );

    // 4. blend_t = 0.5, opacity = 0.5 -> blue basemap shows through proportionally.
    let px_half_op = render_case(&mut globe, 0.5, 0.5);
    let right_half_op = pixel_at(&px_half_op, width, width / 2 + 20, height / 2);
    assert!(
        right_half_op[2] > 140,
        "opacity=0.5 must blend scalar CrossFade cleanly over blue base, got {right_half_op:?}"
    );
}
