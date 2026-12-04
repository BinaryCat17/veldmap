//! Screen-space Band Math, co-grid MRT vs mixed-GSD parity, tight scissor
//! bounds, lazy scratch pool allocation/release, and Sentinel-2 `SCL` masking
//! headless GPU tests.

use std::sync::Arc;

use veldmap_app::gpu_tiles::GpuTileCache;
use veldmap_app::render::{
    ColormapId, DrawBandEpoch, DrawBandMathLayer, DrawBandMathMode, DrawOverlayContent,
    DrawOverlayLayer, DrawOverlayPatch, DrawOverlayTrack, DrawQaMaskConfig, DrawScaledPatchSet,
    DrawScratchBand, DrawScratchMask, OverlayMeshKey, OverlayVertexLayout, WarpPatchSet,
    compute_band_math_scissor_rect,
};
use veldmap_core::expr::BandExpr;
use veldmap_core::geo::{Camera, Frame, Projection};
use veldmap_core::tile::{BandKey, MIN_WARP_SEGMENTS, QuadtreeConfig, SourceId};

use crate::common::{
    TestGlobe, build_empty_snapshot, pixel_at, render_srgb, shared_headless_device,
};

use super::{
    scratch_band, scratch_band_u16, single_patch_layer, upload_overlay_tile, upload_r8u_tile,
    upload_r16u_scientific_tile, upload_r16u_tile, upload_r32f_tile, utm37_test_frame,
};

#[test]
fn band_math_nan_fill_preserves_zero_reflectance_and_scl_masking() {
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

    // Solid blue base layer beneath BandMath so discarded/masked pixels show pure blue.
    let src_base = SourceId::new(980);
    let (_, tex_base) =
        upload_overlay_tile(device, queue, &mut gpu_cache, src_base, 16, 16, |_, _| {
            [0, 0, 255, 255]
        });

    // Quadrants (32x32):
    //   Top-left     (x<16, y<16): NIR = 0.0 (valid zero!), Red = 0.5 -> NDVI = -1.0 (RdYlGn low = red)
    //   Top-right    (x>=16, y<16): NIR = 0.8, Red = 0.1 -> NDVI = +0.778 (RdYlGn high = green)
    //   Bottom-left  (x<16, y>=16): NIR = NaN, Red = 0.5 -> nodata discard (blue base shows)
    //   Bottom-right (x>=16, y>=16): NIR = 0.8, Red = 0.1, SCL = 9 (Cloud High Prob) -> masked to blue base!
    let src_nir = SourceId::new(981);
    let (_, tex_nir) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        src_nir,
        BandKey::Index(0),
        32,
        32,
        |x, y| {
            if x < 16 && y < 16 {
                0.0
            } else if x < 16 && y >= 16 {
                f32::NAN
            } else {
                0.8
            }
        },
    );
    let src_red = SourceId::new(982);
    let (_, tex_red) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        src_red,
        BandKey::Index(0),
        32,
        32,
        |x, _| if x < 16 { 0.5 } else { 0.1 },
    );
    // SCL covers only the right half (cell_rect x in [256..512]) so left half remains
    // uncovered `255` sentinel — testing that class 0 in scl_mask_bits NEVER falsely masks uncovered pixels!
    let src_scl = SourceId::new(983);
    let (_, tex_scl) = upload_r8u_tile(device, queue, &mut gpu_cache, src_scl, 16, 32, |_, y| {
        if y < 16 { 4 } else { 9 } // top-right = Vegetation (4), bottom-right = Cloud High (9)
    });

    let scl_mask_bits = (1u32 << 0) | (1u32 << 9); // mask NoData(0) and Cloud High(9)
    let ndvi_expr = BandExpr::normalized_diff(0, 1).compile().expect("ndvi");
    let make_bm = |qa_enabled: bool| DrawBandMathLayer {
        mode: DrawBandMathMode::scalar(ndvi_expr),
        colormap: ColormapId::RdYlGn,
        invert_colormap: false,
        stretch_min: -1.0,
        stretch_max: 1.0,
        rgb_min: [0.0; 3],
        rgb_max: [1.0; 3],
        rgb_gamma: 1.0,
        rgb_input_is_srgb: false,
        qa_mask: DrawQaMaskConfig {
            enabled: qa_enabled,
            gpu_mode: 0,
            mask_bits: scl_mask_bits,
        },
        epochs: vec![DrawBandEpoch {
            bands: vec![
                scratch_band(&frame, src_nir, 1, 512, 512, 1.0, 0.0, Arc::clone(&tex_nir)),
                scratch_band(&frame, src_red, 2, 512, 512, 1.0, 0.0, Arc::clone(&tex_red)),
            ],
            qa: Some(DrawScratchMask {
                warp: WarpPatchSet {
                    frame: Arc::clone(&frame),
                    image_width: 512,
                    image_height: 512,
                    segments: MIN_WARP_SEGMENTS,
                    patches: vec![DrawOverlayPatch {
                        mesh_key: OverlayMeshKey {
                            source: src_scl,
                            relaid: 3,
                            level: 0,
                            x: 0,
                            y: 0,
                            layout: veldmap_app::render::OverlayVertexLayout::Standard,
                        },
                        cell_rect: [256.0, 0.0, 512.0, 512.0],
                        uv_rect: [0.0, 0.0, 1.0, 1.0],
                        carrier_level: 0,
                        texture: Arc::clone(&tex_scl),
                    }],
                },
                nodata_value: None,
            }),
        }],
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
        layer_id: 9001,
        opacity: 1.0,
        content: DrawOverlayContent::BandMath(Box::new(make_bm(true))),
    });
    let pixels = render_srgb(&mut globe, device, queue, width, height, &Arc::new(snap));

    let is_blue_base = |px: [u8; 4]| px[0] < 20 && px[1] < 20 && px[2] > 235;
    let tl = pixel_at(&pixels, width, width / 2 - 20, height / 2 - 20);
    let tr = pixel_at(&pixels, width, width / 2 + 20, height / 2 - 20);
    let bl = pixel_at(&pixels, width, width / 2 - 20, height / 2 + 20);
    let br = pixel_at(&pixels, width, width / 2 + 20, height / 2 + 20);

    // Top-left: valid 0.0 NIR + uncovered SCL 255 sentinel must render RdYlGn low (reddish), NOT blue base.
    assert!(
        !is_blue_base(tl) && tl[0] > 140 && tl[2] < 80,
        "valid 0.0 reflectance & uncovered 255 SCL sentinel must render NDVI=-1.0 (red), got {tl:?}"
    );
    // Top-right: SCL class 4 (Vegetation, unmasked) + high NDVI must render RdYlGn high (greenish).
    assert!(
        !is_blue_base(tr) && tr[1] > 100 && tr[1] > tr[0],
        "unmasked SCL=4 high NDVI must render RdYlGn green, got {tr:?}"
    );
    // Bottom-left: NaN NIR must discard and reveal blue base.
    assert!(
        is_blue_base(bl),
        "NaN input band must discard to reveal blue base, got {bl:?}"
    );
    // Bottom-right: SCL class 9 (Cloud High Probability) must be masked to reveal blue base.
    assert!(
        is_blue_base(br),
        "SCL=9 cloud-masked quadrant must reveal blue base, got {br:?}"
    );

    // Toggling SCL mask OFF must immediately reveal the NDVI vegetation color in bottom-right!
    let mut snap_unmasked = build_empty_snapshot(cam, width, height, &config);
    snap_unmasked.overlays.push(single_patch_layer(
        &frame,
        src_base,
        1,
        MIN_WARP_SEGMENTS,
        DrawOverlayTrack::Display,
        Arc::clone(&tex_base),
    ));
    snap_unmasked.overlays.push(DrawOverlayLayer {
        layer_id: 9001,
        opacity: 1.0,
        content: DrawOverlayContent::BandMath(Box::new(make_bm(false))),
    });
    let pixels_unmasked = render_srgb(
        &mut globe,
        device,
        queue,
        width,
        height,
        &Arc::new(snap_unmasked),
    );
    let br_unmasked = pixel_at(&pixels_unmasked, width, width / 2 + 20, height / 2 + 20);
    assert!(
        !is_blue_base(br_unmasked) && br_unmasked[1] > 100 && br_unmasked[1] > br_unmasked[0],
        "disabling SCL mask must reveal NDVI green in bottom-right, got {br_unmasked:?}"
    );
}

#[test]
fn band_math_mrt_vs_non_mrt_parity_scissor_painter_order_and_lazy_scratch_release() {
    let Some((device, queue)) = shared_headless_device() else {
        return;
    };

    let (width, height) = (128u32, 128u32);
    let mut globe = TestGlobe::new_srgb(device);
    let mut gpu_cache = GpuTileCache::new(16 * 1024 * 1024);

    let frame_10m = utm37_test_frame();
    // Same geographic footprint represented at half image resolution (256x256, 200 m/px)
    // to exercise the non-MRT multi-GSD path (`can_use_mrt() == false`)!
    let utm37 = Projection::from_epsg(32637).expect("UTM 37N");
    let frame_20m = Arc::new(
        Frame::from_pixel_affine(
            utm37,
            [200.0, 0.0, 500_000.0, 0.0, -200.0, 5_250_000.0],
            256,
            256,
        )
        .expect("utm37 20m"),
    );

    let (clat, clon) = frame_10m.geodetic(0.5, 0.5);
    let cam = Camera::at(clat, clon, 150_000.0);
    let config = QuadtreeConfig::default();

    // Physical RGB: R = 0.8 (DN=9000, scale=0.0001, offset=-0.1), G = 0.4, B = 0.2.
    let src_r = SourceId::new(990);
    let src_g = SourceId::new(991);
    let src_b = SourceId::new(992);
    let (_, tex_r) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        src_r,
        BandKey::Index(0),
        16,
        16,
        |_, _| 9000.0,
    );
    let (_, tex_g) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        src_g,
        BandKey::Index(0),
        16,
        16,
        |_, _| 5000.0,
    );
    let (_, tex_b) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        src_b,
        BandKey::Index(0),
        16,
        16,
        |_, _| 3000.0,
    );

    // 1. MRT path (all 3 bands share 512x512 frame_10m).
    let bm_mrt = DrawBandMathLayer {
        mode: DrawBandMathMode::Rgb,
        colormap: ColormapId::Grayscale,
        invert_colormap: false,
        stretch_min: 0.0,
        stretch_max: 1.0,
        rgb_min: [0.0, 0.0, 0.0],
        rgb_max: [1.0, 1.0, 1.0],
        rgb_gamma: 1.0,
        rgb_input_is_srgb: false,
        qa_mask: DrawQaMaskConfig::default(),
        epochs: vec![DrawBandEpoch {
            bands: vec![
                scratch_band(
                    &frame_10m,
                    src_r,
                    1,
                    512,
                    512,
                    0.0001,
                    -0.1,
                    Arc::clone(&tex_r),
                ),
                scratch_band(
                    &frame_10m,
                    src_g,
                    2,
                    512,
                    512,
                    0.0001,
                    -0.1,
                    Arc::clone(&tex_g),
                ),
                scratch_band(
                    &frame_10m,
                    src_b,
                    3,
                    512,
                    512,
                    0.0001,
                    -0.1,
                    Arc::clone(&tex_b),
                ),
            ],
            qa: None,
        }],
    };
    assert!(
        bm_mrt.can_use_mrt(),
        "co-grid 3-band layer must take MRT path"
    );

    // Verify scissor rect is tight (strictly smaller than full viewport) on-screen,
    // None off-screen, and full viewport when straddling the horizon limb.
    let scissor_on = compute_band_math_scissor_rect(&cam, width, height, &bm_mrt)
        .expect("on-screen scissor rect");
    assert!(
        scissor_on[2] > 0 && scissor_on[3] > 0 && (scissor_on[2] < width || scissor_on[3] < height),
        "on-screen patch scissor should be tight, got {scissor_on:?}"
    );
    let cam_far_side = Camera::at(-clat, (clon + 180.0 + 180.0) % 360.0 - 180.0, 500_000.0);
    let scissor_back = compute_band_math_scissor_rect(&cam_far_side, width, height, &bm_mrt);
    assert_eq!(
        scissor_back,
        Some([0, 0, width, height]),
        "back-hemisphere / horizon fallback must return full viewport safely"
    );
    // 3 deg north is inside the ~6.8 deg horizon limb at 45 km altitude, yet well off-screen (~333 km >> 42 km FOV).
    let cam_offscreen = Camera::at(clat + 3.0, clon, 45_000.0);
    assert_eq!(
        compute_band_math_scissor_rect(&cam_offscreen, width, height, &bm_mrt),
        None,
        "completely off-screen on-hemisphere patch must return empty/None scissor"
    );

    // 2. Non-MRT path (band 2 on 256x256 frame_20m -> mixed-GSD fallback).
    let bm_non_mrt = DrawBandMathLayer {
        epochs: vec![DrawBandEpoch {
            bands: vec![
                scratch_band(
                    &frame_10m,
                    src_r,
                    1,
                    512,
                    512,
                    0.0001,
                    -0.1,
                    Arc::clone(&tex_r),
                ),
                scratch_band(
                    &frame_10m,
                    src_g,
                    2,
                    512,
                    512,
                    0.0001,
                    -0.1,
                    Arc::clone(&tex_g),
                ),
                scratch_band(
                    &frame_20m,
                    src_b,
                    4,
                    256,
                    256,
                    0.0001,
                    -0.1,
                    Arc::clone(&tex_b),
                ),
            ],
            qa: None,
        }],
        ..bm_mrt.clone()
    };
    assert!(
        !bm_non_mrt.can_use_mrt(),
        "mixed-GSD 3-band layer must take non-MRT per-band scratch path"
    );

    let mut snap_mrt = build_empty_snapshot(cam, width, height, &config);
    snap_mrt.overlays.push(DrawOverlayLayer {
        layer_id: 9002,
        opacity: 1.0,
        content: DrawOverlayContent::BandMath(Box::new(bm_mrt.clone())),
    });
    let pixels_mrt = render_srgb(
        &mut globe,
        device,
        queue,
        width,
        height,
        &Arc::new(snap_mrt),
    );
    // Verify lazy scratch pool allocated exact 3x R32Float (no mask) = 12 B/px.
    assert_eq!(
        globe.renderer.scratch_vram_bytes(),
        (width * height * 12) as usize,
        "lazy scratch pool must allocate exact 3x R32Float without mask"
    );

    let mut snap_non_mrt = build_empty_snapshot(cam, width, height, &config);
    snap_non_mrt.overlays.push(DrawOverlayLayer {
        layer_id: 9003,
        opacity: 1.0,
        content: DrawOverlayContent::BandMath(Box::new(bm_non_mrt)),
    });
    let pixels_non_mrt = render_srgb(
        &mut globe,
        device,
        queue,
        width,
        height,
        &Arc::new(snap_non_mrt),
    );

    // Exact pixel parity between MRT and non-MRT paths at patch center!
    // Linear physical reflectance (0.8, 0.4, 0.2) encoded via hardware Rgba8UnormSrgb OETF ->
    // (~231, ~169, ~124) sRGB bytes.
    let px_mrt = pixel_at(&pixels_mrt, width, width / 2, height / 2);
    let px_non_mrt = pixel_at(&pixels_non_mrt, width, width / 2, height / 2);
    assert!(
        px_mrt[0] > 224
            && px_mrt[0] < 238
            && px_mrt[1] > 162
            && px_mrt[1] < 177
            && px_mrt[2] > 117
            && px_mrt[2] < 131,
        "expected linear->sRGB (~231, ~169, ~124) from physical (0.8, 0.4, 0.2), got {px_mrt:?}"
    );
    for c in 0..3 {
        assert!(
            px_mrt[c].abs_diff(px_non_mrt[c]) <= 1,
            "MRT {px_mrt:?} vs non-MRT {px_non_mrt:?} mismatch on channel {c}"
        );
    }

    // 2b. sRGB-encoded display input (`rgb_input_is_srgb = true`) converts sRGB -> linear
    //     before writing to Rgba8UnormSrgb so (0.8, 0.4, 0.2) round-trips to (~204, ~102, ~51)
    //     without double-brightening!
    let bm_srgb_in = DrawBandMathLayer {
        rgb_input_is_srgb: true,
        ..bm_mrt.clone()
    };
    let mut snap_srgb_in = build_empty_snapshot(cam, width, height, &config);
    snap_srgb_in.overlays.push(DrawOverlayLayer {
        layer_id: 9006,
        opacity: 1.0,
        content: DrawOverlayContent::BandMath(Box::new(bm_srgb_in)),
    });
    let pixels_srgb_in = render_srgb(
        &mut globe,
        device,
        queue,
        width,
        height,
        &Arc::new(snap_srgb_in),
    );
    let px_srgb_in = pixel_at(&pixels_srgb_in, width, width / 2, height / 2);
    assert!(
        px_srgb_in[0] > 195
            && px_srgb_in[0] < 214
            && px_srgb_in[1] > 92
            && px_srgb_in[1] < 112
            && px_srgb_in[2] > 42
            && px_srgb_in[2] < 60,
        "expected sRGB round-trip (~204, ~102, ~51) when rgb_input_is_srgb=true, got {px_srgb_in:?}"
    );

    // 3. Pass-2 painter's-order interleaving: Direct bottom (green) -> BandMath -> Direct top (50% blue).
    let src_top = SourceId::new(993);
    let (_, tex_top) =
        upload_overlay_tile(device, queue, &mut gpu_cache, src_top, 16, 16, |_, _| {
            [0, 0, 255, 255]
        });
    let mut top_direct = single_patch_layer(
        &frame_10m,
        src_top,
        5,
        MIN_WARP_SEGMENTS,
        DrawOverlayTrack::Display,
        tex_top,
    );
    top_direct.opacity = 0.5;
    let mut snap_interleaved = build_empty_snapshot(cam, width, height, &config);
    snap_interleaved.overlays.push(DrawOverlayLayer {
        layer_id: 9004,
        opacity: 1.0,
        content: DrawOverlayContent::BandMath(Box::new(bm_mrt)),
    });
    snap_interleaved.overlays.push(top_direct);
    let pixels_interleaved = render_srgb(
        &mut globe,
        device,
        queue,
        width,
        height,
        &Arc::new(snap_interleaved),
    );
    let px_inter = pixel_at(&pixels_interleaved, width, width / 2, height / 2);
    assert!(
        px_inter[2] >= px_mrt[2] + 70 && px_inter[0] < px_mrt[0] - 40,
        "Direct layer above BandMath must composite over BandMath in Pass-2 painter order: before={px_mrt:?}, after={px_inter:?}"
    );

    // 4. Removing the BandMath layer releases all scratch VRAM immediately on the next frame!
    let snap_empty = build_empty_snapshot(cam, width, height, &config);
    let _ = render_srgb(
        &mut globe,
        device,
        queue,
        width,
        height,
        &Arc::new(snap_empty),
    );
    assert_eq!(
        globe.renderer.scratch_vram_bytes(),
        0,
        "scratch pool must release all VRAM immediately when no BandMath layer is visible"
    );

    // 5. H2 regression: distinct projections sharing identical 4 corner lat/lons
    //    (geographic quad vs Web Mercator EPSG:3857) MUST NOT batch into MRT.
    let merc_frame = Arc::new(
        Frame::from_crs_pixel_affine(
            &veldmap_core::geo::CrsSpec::from_epsg(3857).expect("epsg 3857"),
            [8_000.0, 0.0, 0.0, 0.0, -8_000.0, 8_000_000.0],
            512,
            512,
        )
        .expect("mercator frame"),
    );
    let geo_frame = Arc::new(
        Frame::quad([
            merc_frame.geodetic(0.0, 0.0),
            merc_frame.geodetic(1.0, 0.0),
            merc_frame.geodetic(0.0, 1.0),
            merc_frame.geodetic(1.0, 1.0),
        ])
        .expect("quad frame with identical 4 corners"),
    );
    let bm_diff_proj = DrawBandMathLayer {
        mode: DrawBandMathMode::scalar(BandExpr::difference(0, 1).compile().expect("diff")),
        colormap: ColormapId::RdBu,
        invert_colormap: false,
        stretch_min: -1.0,
        stretch_max: 1.0,
        rgb_min: [0.0; 3],
        rgb_max: [1.0; 3],
        rgb_gamma: 1.0,
        rgb_input_is_srgb: false,
        qa_mask: DrawQaMaskConfig::default(),
        epochs: vec![DrawBandEpoch {
            bands: vec![
                scratch_band(
                    &geo_frame,
                    src_r,
                    10,
                    512,
                    512,
                    1.0,
                    0.0,
                    Arc::clone(&tex_r),
                ),
                scratch_band(
                    &merc_frame,
                    src_g,
                    11,
                    512,
                    512,
                    1.0,
                    0.0,
                    Arc::clone(&tex_g),
                ),
            ],
            qa: None,
        }],
    };
    assert!(
        !bm_diff_proj.can_use_mrt(),
        "EPSG:4326 and EPSG:3857 frames sharing 4 corners must not batch into MRT"
    );

    // 6. H3 regression: a trailing empty BandMath layer with no allocated scratch
    //    pool MUST NOT drop the post-overlay graticule pass.
    let mut snap_grat_ref = build_empty_snapshot(cam, width, height, &config);
    snap_grat_ref.show_graticule = true;
    let pixels_grat_ref = render_srgb(
        &mut globe,
        device,
        queue,
        width,
        height,
        &Arc::new(snap_grat_ref),
    );
    let mut snap_trailing_empty = build_empty_snapshot(cam, width, height, &config);
    snap_trailing_empty.show_graticule = true;
    snap_trailing_empty.overlays.push(DrawOverlayLayer {
        layer_id: 9005,
        opacity: 1.0,
        content: DrawOverlayContent::BandMath(Box::new(DrawBandMathLayer {
            epochs: vec![DrawBandEpoch {
                bands: Vec::new(),
                qa: None,
            }],
            ..bm_diff_proj
        })),
    });
    let pixels_trailing_empty = render_srgb(
        &mut globe,
        device,
        queue,
        width,
        height,
        &Arc::new(snap_trailing_empty),
    );
    assert_eq!(
        pixels_grat_ref, pixels_trailing_empty,
        "trailing empty BandMath layer must preserve post-overlay graticule rendering"
    );
}

#[test]
fn band_expr_3band_evi_and_landsat_u16_qa_pixel_bitfield_masking() {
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

    // Solid blue base so masked pixels are unmistakably blue.
    let src_base = SourceId::new(1980);
    let (_, tex_base) =
        upload_overlay_tile(device, queue, &mut gpu_cache, src_base, 16, 16, |_, _| {
            [0, 0, 255, 255]
        });

    // 3-band EVI = 2.5 * (b0 - b1) / (b0 + 6.0 * b1 - 7.5 * b2 + 1.0):
    //   Left half  (x < 16): NIR=0.05, Red=0.25, Blue=0.05 -> EVI = -0.5 / 2.175 = -0.230 (RdYlGn red)
    //   Right half (x >= 16): NIR=0.60, Red=0.05, Blue=0.02 -> EVI = 1.375 / 1.75 = +0.786 (RdYlGn green)
    let (src_nir, src_red, src_blue, src_qa) = (
        SourceId::new(1981),
        SourceId::new(1982),
        SourceId::new(1983),
        SourceId::new(1984),
    );
    let (_, tex_nir) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        src_nir,
        BandKey::Index(0),
        32,
        32,
        |x, _| if x < 16 { 0.05 } else { 0.60 },
    );
    let (_, tex_red) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        src_red,
        BandKey::Index(0),
        32,
        32,
        |x, _| if x < 16 { 0.25 } else { 0.05 },
    );
    let (_, tex_blue) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        src_blue,
        BandKey::Index(0),
        32,
        32,
        |x, _| if x < 16 { 0.05 } else { 0.02 },
    );
    // 16-bit Landsat QA_PIXEL:
    //   Top half (y < 16): Clear land = 21824 (0x5540, bit 6 Clear set, no cloud/fill bits)
    //   Bottom-left  (x < 16, y >= 16): Fill bit = 1 (0x0001, also Landsat GDAL_NODATA = 1!)
    //   Bottom-right (x >= 16, y >= 16): Cloud + Shadow = 22280 (bit 3 Cloud set!)
    let (_, tex_qa) = upload_r16u_tile(device, queue, &mut gpu_cache, src_qa, 32, 32, |x, y| {
        if y < 16 {
            21824u16
        } else if x < 16 {
            1u16
        } else {
            22280u16
        }
    });

    let evi_expr = BandExpr::parse("2.5 * (b0 - b1) / (b0 + 6.0 * b1 - 7.5 * b2 + 1.0)")
        .expect("evi parse")
        .compile()
        .expect("evi compile");
    let qa_bits = (1u32 << 0) | (1u32 << 3) | (1u32 << 4); // Fill | Cloud | Cloud Shadow

    let mut snap = build_empty_snapshot(cam, width, height, &config);
    snap.overlays.push(single_patch_layer(
        &frame,
        src_base,
        1,
        MIN_WARP_SEGMENTS,
        DrawOverlayTrack::Display,
        tex_base,
    ));
    snap.overlays.push(DrawOverlayLayer {
        layer_id: 9890,
        opacity: 1.0,
        content: DrawOverlayContent::BandMath(Box::new(DrawBandMathLayer {
            mode: DrawBandMathMode::scalar(evi_expr),
            colormap: ColormapId::RdYlGn,
            invert_colormap: false,
            stretch_min: -0.5,
            stretch_max: 1.0,
            rgb_min: [0.0; 3],
            rgb_max: [1.0; 3],
            rgb_gamma: 1.0,
            rgb_input_is_srgb: false,
            qa_mask: DrawQaMaskConfig {
                enabled: true,
                gpu_mode: 1, // BitfieldMask
                mask_bits: qa_bits,
            },
            epochs: vec![DrawBandEpoch {
                bands: vec![
                    scratch_band(&frame, src_nir, 10, 512, 512, 1.0, 0.0, tex_nir),
                    scratch_band(&frame, src_red, 11, 512, 512, 1.0, 0.0, tex_red),
                    scratch_band(&frame, src_blue, 12, 512, 512, 1.0, 0.0, tex_blue),
                ],
                qa: Some(DrawScratchMask {
                    warp: WarpPatchSet {
                        frame: Arc::clone(&frame),
                        image_width: 512,
                        image_height: 512,
                        segments: MIN_WARP_SEGMENTS,
                        patches: vec![DrawOverlayPatch {
                            mesh_key: OverlayMeshKey {
                                source: src_qa,
                                relaid: 13,
                                level: 0,
                                x: 0,
                                y: 0,
                                layout: veldmap_app::render::OverlayVertexLayout::Standard,
                            },
                            cell_rect: [0.0, 0.0, 512.0, 512.0],
                            uv_rect: [0.0, 0.0, 1.0, 1.0],
                            carrier_level: 0,
                            texture: tex_qa,
                        }],
                    },
                    // Fill bit `1` is actively masked by `qa_bits`, so `nodata_value` is `None`.
                    nodata_value: None,
                }),
            }],
        })),
    });

    let pixels = render_srgb(&mut globe, device, queue, width, height, &Arc::new(snap));
    let tl = pixel_at(&pixels, width, width / 2 - 20, height / 2 - 20);
    let tr = pixel_at(&pixels, width, width / 2 + 20, height / 2 - 20);
    let bl = pixel_at(&pixels, width, width / 2 - 20, height / 2 + 20);
    let br = pixel_at(&pixels, width, width / 2 + 20, height / 2 + 20);

    // Top-left: clear land, negative EVI -> RdYlGn red/orange (R > G, not blue base).
    assert!(
        tl[0] > 180 && tl[2] < 120,
        "expected negative EVI red at TL, got {tl:?}"
    );
    // Top-right: clear land, high positive EVI -> RdYlGn green (G > R, not blue base).
    assert!(
        tr[1] > 100 && tr[1] > tr[0] && tr[2] < 100,
        "expected positive EVI green at TR, got {tr:?}"
    );
    // Bottom-left: Landsat QA_PIXEL Fill bit (raw == 1) -> masked to blue base!
    assert!(
        bl[2] > 230 && bl[0] < 20 && bl[1] < 20,
        "expected Fill bit masked to blue at BL, got {bl:?}"
    );
    // Bottom-right: Landsat QA_PIXEL Cloud bit (raw == 22280) -> masked to blue base!
    assert!(
        br[2] > 230 && br[0] < 20 && br[1] < 20,
        "expected Cloud bit masked to blue at BR, got {br:?}"
    );
}

#[test]
fn band_math_multi_piece_and_empty_band_scratch_rendering() {
    let Some((device, queue)) = shared_headless_device() else {
        return;
    };
    let (width, height) = (160u32, 160u32);
    let mut globe = TestGlobe::new_srgb(device);
    let mut gpu_cache = GpuTileCache::new(64 * 1024 * 1024);
    let config = QuadtreeConfig::default();

    let frame_full =
        Arc::new(Frame::quad([(5.0, -5.0), (5.0, 5.0), (-5.0, 5.0), (-5.0, -5.0)]).expect("full"));
    let frame_left =
        Arc::new(Frame::quad([(5.0, -5.0), (5.0, 0.0), (-5.0, 0.0), (-5.0, -5.0)]).expect("left"));
    let frame_right =
        Arc::new(Frame::quad([(5.0, 0.0), (5.0, 5.0), (-5.0, 5.0), (-5.0, 0.0)]).expect("right"));
    let cam = Camera::at(0.0, 0.0, 750_000.0);

    let src_base = SourceId::new(1700);
    let src_dsm = SourceId::new(1701);
    let src_dem_l = SourceId::new(1702);
    let src_dem_r = SourceId::new(1703);

    let (_, tex_base) =
        upload_overlay_tile(device, queue, &mut gpu_cache, src_base, 16, 16, |_, _| {
            [0, 0, 255, 255]
        });
    // DSM = 20.0 everywhere.
    let (_, tex_dsm) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        src_dsm,
        BandKey::Index(0),
        16,
        16,
        |_, _| 20.0,
    );
    // Left DEM piece = 19.0 (CHM = 1.0 -> low end of Viridis); Right DEM piece = 0.0 (CHM = 20.0 -> high end).
    let (_, tex_dem_l) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        src_dem_l,
        BandKey::Index(0),
        16,
        16,
        |_, _| 19.0,
    );
    let (_, tex_dem_r) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        src_dem_r,
        BandKey::Index(0),
        16,
        16,
        |_, _| 0.0,
    );

    let make_piece =
        |frame: &Arc<Frame>, src: SourceId, relaid: u64, tex: Arc<_>| DrawScaledPatchSet {
            warp: WarpPatchSet {
                frame: Arc::clone(frame),
                image_width: 256,
                image_height: 256,
                segments: MIN_WARP_SEGMENTS,
                patches: vec![DrawOverlayPatch {
                    mesh_key: OverlayMeshKey {
                        source: src,
                        relaid,
                        level: 0,
                        x: 0,
                        y: 0,
                        layout: OverlayVertexLayout::Standard,
                    },
                    cell_rect: [0.0, 0.0, 256.0, 256.0],
                    uv_rect: [0.0, 0.0, 1.0, 1.0],
                    carrier_level: 0,
                    texture: tex,
                }],
            },
            scale: 1.0,
            offset: 0.0,
            nodata_u16: None,
        };

    let chm_expr = BandExpr::difference(0, 1).compile().expect("diff");
    let multi_piece_bm = DrawBandMathLayer {
        mode: DrawBandMathMode::scalar(chm_expr),
        colormap: ColormapId::RdYlGn,
        invert_colormap: false,
        stretch_min: 0.0,
        stretch_max: 20.0,
        rgb_min: [0.0; 3],
        rgb_max: [1.0; 3],
        rgb_gamma: 1.0,
        rgb_input_is_srgb: false,
        qa_mask: DrawQaMaskConfig::default(),
        epochs: vec![DrawBandEpoch {
            bands: vec![
                scratch_band(&frame_full, src_dsm, 1, 256, 256, 1.0, 0.0, tex_dsm.clone()),
                DrawScratchBand::from_pieces(vec![
                    make_piece(&frame_left, src_dem_l, 2, tex_dem_l),
                    make_piece(&frame_right, src_dem_r, 3, tex_dem_r),
                ]),
            ],
            qa: None,
        }],
    };
    assert!(
        !multi_piece_bm.can_use_mrt(),
        "multi-piece DrawScratchBand must disable MRT fast path"
    );

    let mut snap = build_empty_snapshot(cam, width, height, &config);
    snap.overlays.push(single_patch_layer(
        &frame_full,
        src_base,
        1,
        MIN_WARP_SEGMENTS,
        DrawOverlayTrack::Display,
        tex_base.clone(),
    ));
    snap.overlays.push(DrawOverlayLayer {
        layer_id: 9895,
        opacity: 1.0,
        content: DrawOverlayContent::BandMath(Box::new(multi_piece_bm)),
    });
    let pixels = render_srgb(&mut globe, device, queue, width, height, &Arc::new(snap));
    let left_px = pixel_at(&pixels, width, width / 2 - 20, height / 2);
    let right_px = pixel_at(&pixels, width, width / 2 + 20, height / 2);
    // Left: CHM = 1.0 -> RdYlGn low red (R > G); Right: CHM = 20.0 -> RdYlGn high green (G > R).
    assert!(
        left_px[0] > 160 && left_px[0] > left_px[1] && left_px[2] < 100,
        "left piece must evaluate b0 - left_piece to RdYlGn red, got {left_px:?}"
    );
    assert!(
        right_px[1] > 100 && right_px[1] > right_px[0] && right_px[2] < 100,
        "right piece must evaluate b0 - right_piece to RdYlGn green, got {right_px:?}"
    );

    // Empty-pieces band must disable MRT and clear cleanly to quiet-NaN (blue base shows through).
    let empty_band_bm = DrawBandMathLayer {
        mode: DrawBandMathMode::scalar(chm_expr),
        colormap: ColormapId::RdYlGn,
        invert_colormap: false,
        stretch_min: 0.0,
        stretch_max: 20.0,
        rgb_min: [0.0; 3],
        rgb_max: [1.0; 3],
        rgb_gamma: 1.0,
        rgb_input_is_srgb: false,
        qa_mask: DrawQaMaskConfig::default(),
        epochs: vec![DrawBandEpoch {
            bands: vec![
                scratch_band(&frame_full, src_dsm, 1, 256, 256, 1.0, 0.0, tex_dsm),
                DrawScratchBand::from_pieces(Vec::new()),
            ],
            qa: None,
        }],
    };
    assert!(
        !empty_band_bm.can_use_mrt(),
        "empty-pieces DrawScratchBand must disable MRT fast path"
    );
    let mut snap_empty = build_empty_snapshot(cam, width, height, &config);
    snap_empty.overlays.push(single_patch_layer(
        &frame_full,
        src_base,
        1,
        MIN_WARP_SEGMENTS,
        DrawOverlayTrack::Display,
        tex_base,
    ));
    snap_empty.overlays.push(DrawOverlayLayer {
        layer_id: 9896,
        opacity: 1.0,
        content: DrawOverlayContent::BandMath(Box::new(empty_band_bm)),
    });
    let empty_pixels = render_srgb(
        &mut globe,
        device,
        queue,
        width,
        height,
        &Arc::new(snap_empty),
    );
    let center_px = pixel_at(&empty_pixels, width, width / 2, height / 2);
    assert!(
        center_px[2] > 230 && center_px[0] < 20 && center_px[1] < 20,
        "empty-pieces band must clear to NaN so base blue layer shows through, got {center_px:?}"
    );
}

#[test]
fn qa_mask_3x3_dilation_applies_to_visual_rgb_only_and_keeps_scalar_exact() {
    let Some((device, queue)) = shared_headless_device() else {
        return;
    };

    let (width, height) = (128u32, 128u32);
    let mut globe = TestGlobe::new_srgb(device);
    let mut gpu_cache = GpuTileCache::new(16 * 1024 * 1024);

    let frame = utm37_test_frame();
    let (clat, clon) = frame.geodetic(0.5, 0.5);
    let cam = Camera::at(clat, clon, 40_000.0);
    let config = QuadtreeConfig::default();

    // Solid blue base so masked pixels are unmistakably blue.
    let src_base = SourceId::new(2980);
    let (_, tex_base) =
        upload_overlay_tile(device, queue, &mut gpu_cache, src_base, 16, 16, |_, _| {
            [0, 0, 255, 255]
        });

    let (src_b0, src_b1, src_b2, src_scl) = (
        SourceId::new(2981),
        SourceId::new(2982),
        SourceId::new(2983),
        SourceId::new(2984),
    );
    // Uniform green RGB = (0.0, 0.8, 0.0) and uniform positive NDVI (NIR=0.8, Red=0.1 -> +0.78).
    let (_, tex_hi) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        src_b0,
        BandKey::Index(0),
        16,
        16,
        |_, _| 0.8,
    );
    let (_, tex_lo) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        src_b1,
        BandKey::Index(0),
        16,
        16,
        |_, _| 0.1,
    );
    let (_, tex_zero) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        src_b2,
        BandKey::Index(0),
        16,
        16,
        |_, _| 0.0,
    );
    // 16x16 SCL texture: left half (x <= 7) is Cloud High (9), right half (x >= 8) is Clear (4).
    // Each source texel spans 32 image cells (~12 screen px at 40 km altitude).
    // Texel x = 8 (1 texel right of boundary) is adjacent to x = 7 (cloud) so 3x3 dilation masks it,
    // while texel x >= 9 (2+ texels right of boundary) stays clear in both RGB and Scalar modes.
    let (_, tex_scl) = upload_r8u_tile(device, queue, &mut gpu_cache, src_scl, 16, 16, |x, _| {
        if x < 8 { 9 } else { 4 }
    });
    let make_qa = || {
        Some(DrawScratchMask {
            warp: WarpPatchSet {
                frame: Arc::clone(&frame),
                image_width: 512,
                image_height: 512,
                segments: MIN_WARP_SEGMENTS,
                patches: vec![DrawOverlayPatch {
                    mesh_key: OverlayMeshKey {
                        source: src_scl,
                        relaid: 20,
                        level: 0,
                        x: 0,
                        y: 0,
                        layout: OverlayVertexLayout::Standard,
                    },
                    cell_rect: [0.0, 0.0, 512.0, 512.0],
                    uv_rect: [0.0, 0.0, 1.0, 1.0],
                    carrier_level: 0,
                    texture: Arc::clone(&tex_scl),
                }],
            },
            nodata_value: None,
        })
    };

    let qa_cfg = DrawQaMaskConfig {
        enabled: true,
        gpu_mode: 0,
        mask_bits: 1u32 << 9,
    };

    // 1. Visual RGB mode: 3x3 source-texel dilation masks texel x = 8 (adjacent to x = 7 cloud).
    let mut snap_rgb = build_empty_snapshot(cam, width, height, &config);
    snap_rgb.overlays.push(single_patch_layer(
        &frame,
        src_base,
        1,
        MIN_WARP_SEGMENTS,
        DrawOverlayTrack::Display,
        Arc::clone(&tex_base),
    ));
    snap_rgb.overlays.push(DrawOverlayLayer {
        layer_id: 9910,
        opacity: 1.0,
        content: DrawOverlayContent::BandMath(Box::new(DrawBandMathLayer {
            mode: DrawBandMathMode::Rgb,
            colormap: ColormapId::Grayscale,
            invert_colormap: false,
            stretch_min: 0.0,
            stretch_max: 1.0,
            rgb_min: [0.0; 3],
            rgb_max: [1.0; 3],
            rgb_gamma: 1.0,
            rgb_input_is_srgb: false,
            qa_mask: qa_cfg,
            epochs: vec![DrawBandEpoch {
                bands: vec![
                    scratch_band(
                        &frame,
                        src_b2,
                        21,
                        512,
                        512,
                        1.0,
                        0.0,
                        Arc::clone(&tex_zero),
                    ),
                    scratch_band(&frame, src_b0, 22, 512, 512, 1.0, 0.0, Arc::clone(&tex_hi)),
                    scratch_band(
                        &frame,
                        src_b2,
                        23,
                        512,
                        512,
                        1.0,
                        0.0,
                        Arc::clone(&tex_zero),
                    ),
                ],
                qa: make_qa(),
            }],
        })),
    });
    let px_rgb = render_srgb(
        &mut globe,
        device,
        queue,
        width,
        height,
        &Arc::new(snap_rgb),
    );

    // 2. Scientific Scalar mode (NDVI): exact 1:1 source texel (NO dilation) leaves texel x = 8 unmasked!
    let ndvi_expr = BandExpr::normalized_diff(0, 1).compile().expect("ndvi");
    let mut snap_scalar = build_empty_snapshot(cam, width, height, &config);
    snap_scalar.overlays.push(single_patch_layer(
        &frame,
        src_base,
        1,
        MIN_WARP_SEGMENTS,
        DrawOverlayTrack::Display,
        tex_base,
    ));
    snap_scalar.overlays.push(DrawOverlayLayer {
        layer_id: 9911,
        opacity: 1.0,
        content: DrawOverlayContent::BandMath(Box::new(DrawBandMathLayer {
            mode: DrawBandMathMode::scalar(ndvi_expr),
            colormap: ColormapId::RdYlGn,
            invert_colormap: false,
            stretch_min: -1.0,
            stretch_max: 1.0,
            rgb_min: [0.0; 3],
            rgb_max: [1.0; 3],
            rgb_gamma: 1.0,
            rgb_input_is_srgb: false,
            qa_mask: qa_cfg,
            epochs: vec![DrawBandEpoch {
                bands: vec![
                    scratch_band(&frame, src_b0, 31, 512, 512, 1.0, 0.0, tex_hi),
                    scratch_band(&frame, src_b1, 32, 512, 512, 1.0, 0.0, tex_lo),
                ],
                qa: make_qa(),
            }],
        })),
    });
    let px_scalar = render_srgb(
        &mut globe,
        device,
        queue,
        width,
        height,
        &Arc::new(snap_scalar),
    );

    let is_blue_base = |px: [u8; 4]| px[0] < 20 && px[1] < 20 && px[2] > 230;
    let rgb_adj = pixel_at(&px_rgb, width, width / 2 + 5, height / 2);
    let rgb_far = pixel_at(&px_rgb, width, width / 2 + 24, height / 2);
    let scalar_adj = pixel_at(&px_scalar, width, width / 2 + 5, height / 2);
    let scalar_cloud = pixel_at(&px_scalar, width, width / 2 - 5, height / 2);

    assert!(
        is_blue_base(rgb_adj),
        "RGB visual mode must dilate QA mask by 1 source texel onto adjacent clear texel, got {rgb_adj:?}"
    );
    assert!(
        !is_blue_base(rgb_far) && rgb_far[1] > 200,
        "RGB visual mode must keep clear texels 2+ texels from cloud unmasked (green), got {rgb_far:?}"
    );
    assert!(
        !is_blue_base(scalar_adj) && scalar_adj[1] > 100 && scalar_adj[1] > scalar_adj[0],
        "Scalar scientific mode must NOT dilate QA mask (adjacent clear texel stays NDVI green), got {scalar_adj:?}"
    );
    assert!(
        is_blue_base(scalar_cloud),
        "Scalar scientific mode must still mask exact cloud texel x=7, got {scalar_cloud:?}"
    );
}

#[test]
fn band_math_r16u_ndvi_rgb_mrt_mixed_r32f_and_direct_scientific_match_r32f_reference() {
    let Some((device, queue)) = shared_headless_device() else {
        return;
    };

    let frame = utm37_test_frame();
    let (lat, lon) = frame.geodetic(0.5, 0.5);
    let cam = Camera::at(lat, lon, 18_000.0);
    let config = QuadtreeConfig::geodetic(0);
    let (width, height) = (128u32, 128u32);
    let mut cache = GpuTileCache::new(64 * 1024 * 1024);
    let mut globe = TestGlobe::new_srgb(device);

    // Solid pure blue base layer to verify clean nodata = 0 discard.
    let src_base = SourceId::from_stable_key("r16u-parity-base");
    let (_, tex_base) = upload_overlay_tile(device, queue, &mut cache, src_base, 16, 16, |_, _| {
        [0, 0, 255, 255]
    });

    let assert_pixels_close = |label: &str, actual: [u8; 4], expected: [u8; 4]| {
        for ch in 0..4 {
            assert!(
                actual[ch].abs_diff(expected[ch]) <= 2,
                "{label}: channel {ch} diverged (actual={actual:?}, expected={expected:?})"
            );
        }
    };
    let is_blue_base = |px: [u8; 4]| px[0] < 20 && px[1] < 20 && px[2] > 230;
    let render_layers = |globe: &mut TestGlobe, layers: Vec<DrawOverlayLayer>| -> Vec<u8> {
        let mut snap = build_empty_snapshot(cam, width, height, &config);
        snap.overlays = layers;
        render_srgb(globe, device, queue, width, height, &Arc::new(snap))
    };

    // 1. Two-band NDVI (`scale = 0.0001, offset = 0.0, nodata = 0`):
    //    Left half = 0 (nodata -> discards to blue base); Right half = NIR 8000 (0.8), Red 2000 (0.2) -> NDVI 0.6.
    let ndvi_expr = BandExpr::normalized_diff(0, 1).compile().expect("ndvi");
    let (_, u16_nir) = upload_r16u_scientific_tile(
        device,
        queue,
        &mut cache,
        SourceId::from_stable_key("r16u-ndvi-nir"),
        BandKey::Index(0),
        32,
        32,
        Some(0),
        |x, _| if x < 16 { 0 } else { 8000 },
    );
    let (_, u16_red) = upload_r16u_scientific_tile(
        device,
        queue,
        &mut cache,
        SourceId::from_stable_key("r16u-ndvi-red"),
        BandKey::Index(0),
        32,
        32,
        Some(0),
        |x, _| if x < 16 { 0 } else { 2000 },
    );
    let (_, f32_nir) = upload_r32f_tile(
        device,
        queue,
        &mut cache,
        SourceId::from_stable_key("r32f-ndvi-nir"),
        BandKey::Index(0),
        32,
        32,
        |x, _| if x < 16 { f32::NAN } else { 8000.0 },
    );
    let (_, f32_red) = upload_r32f_tile(
        device,
        queue,
        &mut cache,
        SourceId::from_stable_key("r32f-ndvi-red"),
        BandKey::Index(0),
        32,
        32,
        |x, _| if x < 16 { f32::NAN } else { 2000.0 },
    );

    let ndvi_u16_layer = DrawBandMathLayer {
        mode: DrawBandMathMode::scalar(ndvi_expr),
        colormap: ColormapId::RdYlGn,
        invert_colormap: false,
        stretch_min: -1.0,
        stretch_max: 1.0,
        rgb_min: [0.0; 3],
        rgb_max: [1.0; 3],
        rgb_gamma: 1.0,
        rgb_input_is_srgb: false,
        qa_mask: DrawQaMaskConfig::default(),
        epochs: vec![DrawBandEpoch {
            bands: vec![
                scratch_band_u16(
                    &frame,
                    SourceId::from_stable_key("r16u-ndvi-nir"),
                    10,
                    512,
                    512,
                    0.0001,
                    0.0,
                    Some(0),
                    Arc::clone(&u16_nir),
                ),
                scratch_band_u16(
                    &frame,
                    SourceId::from_stable_key("r16u-ndvi-red"),
                    11,
                    512,
                    512,
                    0.0001,
                    0.0,
                    Some(0),
                    Arc::clone(&u16_red),
                ),
            ],
            qa: None,
        }],
    };
    assert!(
        ndvi_u16_layer.can_use_mrt(),
        "homogeneous R16Uint NDVI bands must take the co-grid MRT fast path"
    );

    let ndvi_f32_layer = DrawBandMathLayer {
        epochs: vec![DrawBandEpoch {
            bands: vec![
                scratch_band(
                    &frame,
                    SourceId::from_stable_key("r32f-ndvi-nir"),
                    12,
                    512,
                    512,
                    0.0001,
                    0.0,
                    Arc::clone(&f32_nir),
                ),
                scratch_band(
                    &frame,
                    SourceId::from_stable_key("r32f-ndvi-red"),
                    13,
                    512,
                    512,
                    0.0001,
                    0.0,
                    Arc::clone(&f32_red),
                ),
            ],
            qa: None,
        }],
        ..ndvi_u16_layer.clone()
    };

    let px_ndvi_u16 = render_layers(
        &mut globe,
        vec![
            single_patch_layer(
                &frame,
                src_base,
                1,
                MIN_WARP_SEGMENTS,
                DrawOverlayTrack::Display,
                Arc::clone(&tex_base),
            ),
            DrawOverlayLayer {
                layer_id: 201,
                opacity: 1.0,
                content: DrawOverlayContent::BandMath(Box::new(ndvi_u16_layer)),
            },
        ],
    );
    let px_ndvi_f32 = render_layers(
        &mut globe,
        vec![
            single_patch_layer(
                &frame,
                src_base,
                1,
                MIN_WARP_SEGMENTS,
                DrawOverlayTrack::Display,
                Arc::clone(&tex_base),
            ),
            DrawOverlayLayer {
                layer_id: 202,
                opacity: 1.0,
                content: DrawOverlayContent::BandMath(Box::new(ndvi_f32_layer)),
            },
        ],
    );
    let ndvi_left = pixel_at(&px_ndvi_u16, width, width / 2 - 20, height / 2);
    let ndvi_right_u16 = pixel_at(&px_ndvi_u16, width, width / 2 + 20, height / 2);
    let ndvi_right_f32 = pixel_at(&px_ndvi_f32, width, width / 2 + 20, height / 2);
    assert!(
        is_blue_base(ndvi_left),
        "R16Uint NDVI nodata=0 left half must discard cleanly to blue base, got {ndvi_left:?}"
    );
    assert!(
        !is_blue_base(ndvi_right_u16) && ndvi_right_u16[1] > ndvi_right_u16[0],
        "R16Uint NDVI 0.6 right half must render lush green, got {ndvi_right_u16:?}"
    );
    assert_pixels_close("NDVI R16Uint vs R32Float", ndvi_right_u16, ndvi_right_f32);

    // 2. Three-band Sentinel-2 L2A RGB (`scale = 0.0001, offset = -0.1, nodata = 0`, MRT fast path!):
    //    Right half DNs: R=3500 (0.25), G=2500 (0.15), B=1500 (0.05) over [0.0, 0.35].
    let (_, u16_r) = upload_r16u_scientific_tile(
        device,
        queue,
        &mut cache,
        SourceId::from_stable_key("r16u-rgb-r"),
        BandKey::Index(0),
        32,
        32,
        Some(0),
        |x, _| if x < 16 { 0 } else { 3500 },
    );
    let (_, u16_g) = upload_r16u_scientific_tile(
        device,
        queue,
        &mut cache,
        SourceId::from_stable_key("r16u-rgb-g"),
        BandKey::Index(0),
        32,
        32,
        Some(0),
        |x, _| if x < 16 { 0 } else { 2500 },
    );
    let (_, u16_b) = upload_r16u_scientific_tile(
        device,
        queue,
        &mut cache,
        SourceId::from_stable_key("r16u-rgb-b"),
        BandKey::Index(0),
        32,
        32,
        Some(0),
        |x, _| if x < 16 { 0 } else { 1500 },
    );
    let (_, f32_r) = upload_r32f_tile(
        device,
        queue,
        &mut cache,
        SourceId::from_stable_key("r32f-rgb-r"),
        BandKey::Index(0),
        32,
        32,
        |x, _| if x < 16 { f32::NAN } else { 3500.0 },
    );
    let (_, f32_g) = upload_r32f_tile(
        device,
        queue,
        &mut cache,
        SourceId::from_stable_key("r32f-rgb-g"),
        BandKey::Index(0),
        32,
        32,
        |x, _| if x < 16 { f32::NAN } else { 2500.0 },
    );
    let (_, f32_b) = upload_r32f_tile(
        device,
        queue,
        &mut cache,
        SourceId::from_stable_key("r32f-rgb-b"),
        BandKey::Index(0),
        32,
        32,
        |x, _| if x < 16 { f32::NAN } else { 1500.0 },
    );

    let rgb_u16_layer = DrawBandMathLayer {
        mode: DrawBandMathMode::Rgb,
        colormap: ColormapId::Viridis,
        invert_colormap: false,
        stretch_min: 0.0,
        stretch_max: 1.0,
        rgb_min: [0.0; 3],
        rgb_max: [0.35; 3],
        rgb_gamma: 1.0,
        rgb_input_is_srgb: false,
        qa_mask: DrawQaMaskConfig::default(),
        epochs: vec![DrawBandEpoch {
            bands: vec![
                scratch_band_u16(
                    &frame,
                    SourceId::from_stable_key("r16u-rgb-r"),
                    20,
                    512,
                    512,
                    0.0001,
                    -0.1,
                    Some(0),
                    Arc::clone(&u16_r),
                ),
                scratch_band_u16(
                    &frame,
                    SourceId::from_stable_key("r16u-rgb-g"),
                    21,
                    512,
                    512,
                    0.0001,
                    -0.1,
                    Some(0),
                    Arc::clone(&u16_g),
                ),
                scratch_band_u16(
                    &frame,
                    SourceId::from_stable_key("r16u-rgb-b"),
                    22,
                    512,
                    512,
                    0.0001,
                    -0.1,
                    Some(0),
                    Arc::clone(&u16_b),
                ),
            ],
            qa: None,
        }],
    };
    assert!(
        rgb_u16_layer.can_use_mrt(),
        "homogeneous R16Uint 3-band RGB must take the co-grid MRT fast path"
    );
    let rgb_f32_layer = DrawBandMathLayer {
        epochs: vec![DrawBandEpoch {
            bands: vec![
                scratch_band(
                    &frame,
                    SourceId::from_stable_key("r32f-rgb-r"),
                    23,
                    512,
                    512,
                    0.0001,
                    -0.1,
                    f32_r,
                ),
                scratch_band(
                    &frame,
                    SourceId::from_stable_key("r32f-rgb-g"),
                    24,
                    512,
                    512,
                    0.0001,
                    -0.1,
                    f32_g,
                ),
                scratch_band(
                    &frame,
                    SourceId::from_stable_key("r32f-rgb-b"),
                    25,
                    512,
                    512,
                    0.0001,
                    -0.1,
                    f32_b,
                ),
            ],
            qa: None,
        }],
        ..rgb_u16_layer.clone()
    };

    let px_rgb_u16 = render_layers(
        &mut globe,
        vec![
            single_patch_layer(
                &frame,
                src_base,
                1,
                MIN_WARP_SEGMENTS,
                DrawOverlayTrack::Display,
                Arc::clone(&tex_base),
            ),
            DrawOverlayLayer {
                layer_id: 203,
                opacity: 1.0,
                content: DrawOverlayContent::BandMath(Box::new(rgb_u16_layer)),
            },
        ],
    );
    let px_rgb_f32 = render_layers(
        &mut globe,
        vec![
            single_patch_layer(
                &frame,
                src_base,
                1,
                MIN_WARP_SEGMENTS,
                DrawOverlayTrack::Display,
                Arc::clone(&tex_base),
            ),
            DrawOverlayLayer {
                layer_id: 204,
                opacity: 1.0,
                content: DrawOverlayContent::BandMath(Box::new(rgb_f32_layer)),
            },
        ],
    );
    let rgb_left = pixel_at(&px_rgb_u16, width, width / 2 - 20, height / 2);
    let rgb_right_u16 = pixel_at(&px_rgb_u16, width, width / 2 + 20, height / 2);
    let rgb_right_f32 = pixel_at(&px_rgb_f32, width, width / 2 + 20, height / 2);
    assert!(
        is_blue_base(rgb_left),
        "R16Uint RGB nodata=0 left half must discard cleanly to blue base, got {rgb_left:?}"
    );
    assert!(
        rgb_right_u16[0] > rgb_right_u16[1] && rgb_right_u16[1] > rgb_right_u16[2],
        "Sentinel-2 RGB reflectance ordering R(0.25) > G(0.15) > B(0.05) must hold, got {rgb_right_u16:?}"
    );
    assert_pixels_close("RGB R16Uint vs R32Float", rgb_right_u16, rgb_right_f32);

    // 3. Mixed R16Uint (optical b0) + R32Float (float/DEM b1):
    //    Must cleanly disable MRT and fall back to per-band scratch passes matching R32Float ref!
    let diff_expr = BandExpr::parse("b0 - b1")
        .expect("parse")
        .compile()
        .expect("compile");
    let mixed_layer = DrawBandMathLayer {
        mode: DrawBandMathMode::scalar(diff_expr),
        colormap: ColormapId::Viridis,
        invert_colormap: false,
        stretch_min: 0.0,
        stretch_max: 1.0,
        rgb_min: [0.0; 3],
        rgb_max: [1.0; 3],
        rgb_gamma: 1.0,
        rgb_input_is_srgb: false,
        qa_mask: DrawQaMaskConfig::default(),
        epochs: vec![DrawBandEpoch {
            bands: vec![
                scratch_band_u16(
                    &frame,
                    SourceId::from_stable_key("r16u-ndvi-nir"),
                    30,
                    512,
                    512,
                    0.0001,
                    0.0,
                    Some(0),
                    Arc::clone(&u16_nir),
                ),
                scratch_band(
                    &frame,
                    SourceId::from_stable_key("r32f-ndvi-red"),
                    31,
                    512,
                    512,
                    0.0001,
                    0.0,
                    Arc::clone(&f32_red),
                ),
            ],
            qa: None,
        }],
    };
    assert!(
        !mixed_layer.can_use_mrt(),
        "mixed R16Uint + R32Float BandMath must fall back to per-band scratch passes"
    );
    let mixed_ref = DrawBandMathLayer {
        epochs: vec![DrawBandEpoch {
            bands: vec![
                scratch_band(
                    &frame,
                    SourceId::from_stable_key("r32f-ndvi-nir"),
                    32,
                    512,
                    512,
                    0.0001,
                    0.0,
                    Arc::clone(&f32_nir),
                ),
                scratch_band(
                    &frame,
                    SourceId::from_stable_key("r32f-ndvi-red"),
                    33,
                    512,
                    512,
                    0.0001,
                    0.0,
                    Arc::clone(&f32_red),
                ),
            ],
            qa: None,
        }],
        ..mixed_layer.clone()
    };
    let px_mixed = render_layers(
        &mut globe,
        vec![
            single_patch_layer(
                &frame,
                src_base,
                1,
                MIN_WARP_SEGMENTS,
                DrawOverlayTrack::Display,
                Arc::clone(&tex_base),
            ),
            DrawOverlayLayer {
                layer_id: 205,
                opacity: 1.0,
                content: DrawOverlayContent::BandMath(Box::new(mixed_layer)),
            },
        ],
    );
    let px_mixed_ref = render_layers(
        &mut globe,
        vec![
            single_patch_layer(
                &frame,
                src_base,
                1,
                MIN_WARP_SEGMENTS,
                DrawOverlayTrack::Display,
                Arc::clone(&tex_base),
            ),
            DrawOverlayLayer {
                layer_id: 206,
                opacity: 1.0,
                content: DrawOverlayContent::BandMath(Box::new(mixed_ref)),
            },
        ],
    );
    assert!(
        is_blue_base(pixel_at(&px_mixed, width, width / 2 - 20, height / 2)),
        "Mixed R16Uint+R32Float nodata left half must discard cleanly"
    );
    assert_pixels_close(
        "Mixed R16Uint+R32Float vs R32Float",
        pixel_at(&px_mixed, width, width / 2 + 20, height / 2),
        pixel_at(&px_mixed_ref, width, width / 2 + 20, height / 2),
    );

    // 4. Standalone Direct SingleRaster Scientific R16Uint (`overlay_scientific_u16.wgsl`) vs R32Float:
    let px_direct_u16 = render_layers(
        &mut globe,
        vec![
            single_patch_layer(
                &frame,
                src_base,
                1,
                MIN_WARP_SEGMENTS,
                DrawOverlayTrack::Display,
                Arc::clone(&tex_base),
            ),
            single_patch_layer(
                &frame,
                SourceId::from_stable_key("r16u-rgb-r"),
                40,
                MIN_WARP_SEGMENTS,
                DrawOverlayTrack::Scientific {
                    scale: 0.0001,
                    offset: -0.1,
                    stretch_min: 0.0,
                    stretch_max: 0.25,
                    log10_db: false,
                    colormap: ColormapId::Grayscale,
                    invert_colormap: false,
                    nodata_u16: Some(0),
                },
                Arc::clone(&u16_r),
            ),
        ],
    );
    let direct_left = pixel_at(&px_direct_u16, width, width / 2 - 20, height / 2);
    let direct_right = pixel_at(&px_direct_u16, width, width / 2 + 20, height / 2);
    assert!(
        is_blue_base(direct_left),
        "Direct Scientific R16Uint nodata=0 must discard cleanly to blue base, got {direct_left:?}"
    );
    assert!(
        direct_right[0] > 240 && direct_right[1] > 240 && direct_right[2] > 240,
        "Direct Scientific R16Uint (3500*0.0001-0.1=0.25 on [0,0.25] Grayscale) must map to white, got {direct_right:?}"
    );
}

#[test]
fn band_math_gpu_ndiff_guards_negative_sentinel2_boa_reflectance() {
    let Some((device, queue)) = shared_headless_device() else {
        return;
    };

    let frame = utm37_test_frame();
    let (lat, lon) = frame.geodetic(0.5, 0.5);
    let cam = Camera::at(lat, lon, 18_000.0);
    let config = QuadtreeConfig::geodetic(0);
    let (width, height) = (128u32, 128u32);
    let mut cache = GpuTileCache::new(64 * 1024 * 1024);
    let mut globe = TestGlobe::new_srgb(device);

    // Solid pure blue base layer to verify NaN discard on both-negative/zero pixels.
    let src_base = SourceId::from_stable_key("ndiff-neg-boa-base");
    let (_, tex_base) = upload_overlay_tile(device, queue, &mut cache, src_base, 16, 16, |_, _| {
        [0, 0, 255, 255]
    });

    // Four quadrants covering negative Sentinel-2 C1 L2A BOA residuals + positive parity:
    // TL: (-0.01, +0.009) -> -1.0 (RdYlGn red, NOT +19.0 green blow-up!)
    // TR: (-0.02, -0.005) -> NaN  (discard to pure blue base)
    // BL: (-0.01,  0.0  ) -> NaN  (discard to pure blue base)
    // BR: (+0.60, +0.20 ) -> +0.5 (RdYlGn green)
    let src_b0 = SourceId::from_stable_key("ndiff-neg-boa-b0");
    let src_b1 = SourceId::from_stable_key("ndiff-neg-boa-b1");
    let (_, tex_b0) = upload_r32f_tile(
        device,
        queue,
        &mut cache,
        src_b0,
        BandKey::Index(0),
        32,
        32,
        |x, y| match (x < 16, y < 16) {
            (true, true) => -0.01,
            (false, true) => -0.02,
            (true, false) => -0.01,
            (false, false) => 0.6,
        },
    );
    let (_, tex_b1) = upload_r32f_tile(
        device,
        queue,
        &mut cache,
        src_b1,
        BandKey::Index(0),
        32,
        32,
        |x, y| match (x < 16, y < 16) {
            (true, true) => 0.009,
            (false, true) => -0.005,
            (true, false) => 0.0,
            (false, false) => 0.2,
        },
    );

    let ndvi_expr = BandExpr::normalized_diff(0, 1).compile().expect("ndvi");
    let mut snap = build_empty_snapshot(cam, width, height, &config);
    snap.overlays.push(single_patch_layer(
        &frame,
        src_base,
        1,
        MIN_WARP_SEGMENTS,
        DrawOverlayTrack::Display,
        tex_base,
    ));
    snap.overlays.push(DrawOverlayLayer {
        layer_id: 9950,
        opacity: 1.0,
        content: DrawOverlayContent::BandMath(Box::new(DrawBandMathLayer {
            mode: DrawBandMathMode::scalar(ndvi_expr),
            colormap: ColormapId::RdYlGn,
            invert_colormap: false,
            stretch_min: -1.0,
            stretch_max: 1.0,
            rgb_min: [0.0; 3],
            rgb_max: [1.0; 3],
            rgb_gamma: 1.0,
            rgb_input_is_srgb: false,
            qa_mask: DrawQaMaskConfig::default(),
            epochs: vec![DrawBandEpoch {
                bands: vec![
                    scratch_band(&frame, src_b0, 11, 512, 512, 1.0, 0.0, tex_b0),
                    scratch_band(&frame, src_b1, 12, 512, 512, 1.0, 0.0, tex_b1),
                ],
                qa: None,
            }],
        })),
    });

    let pixels = render_srgb(&mut globe, device, queue, width, height, &Arc::new(snap));
    let is_blue_base = |px: [u8; 4]| px[0] < 20 && px[1] < 20 && px[2] > 230;
    let tl = pixel_at(&pixels, width, width / 2 - 20, height / 2 - 20);
    let tr = pixel_at(&pixels, width, width / 2 + 20, height / 2 - 20);
    let bl = pixel_at(&pixels, width, width / 2 - 20, height / 2 + 20);
    let br = pixel_at(&pixels, width, width / 2 + 20, height / 2 + 20);

    assert!(
        tl[0] > 140 && tl[0] > tl[1].saturating_add(80) && tl[2] < 80,
        "TL (-0.01, +0.009) must clamp to -1.0 (RdYlGn red, not blown-up green), got {tl:?}"
    );
    assert!(
        is_blue_base(tr),
        "TR (-0.02, -0.005) must evaluate to NaN and discard to pure blue base, got {tr:?}"
    );
    assert!(
        is_blue_base(bl),
        "BL (-0.01, 0.0) must evaluate to NaN and discard to pure blue base, got {bl:?}"
    );
    assert!(
        br[1] > 140 && br[1] > br[0].saturating_add(30),
        "BR (+0.6, +0.2) must preserve positive NDVI +0.5 (RdYlGn green), got {br:?}"
    );
}
