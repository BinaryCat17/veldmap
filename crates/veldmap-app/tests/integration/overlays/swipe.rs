//! Split-screen swipe curtain scissor clipping tests across Direct and
//! Band Math overlays without rebuilding `DrawSnapshot`.

use std::sync::Arc;

use veldmap_app::gpu_tiles::GpuTileCache;
use veldmap_app::render::{
    ColormapId, DrawBandEpoch, DrawBandMathLayer, DrawBandMathMode, DrawOverlayContent,
    DrawOverlayLayer, DrawOverlayTrack, DrawQaMaskConfig, DrawTemporalEpochSwipeLayer,
    RenderParams, SwipeRenderState,
};
use veldmap_core::geo::{Camera, Frame};
use veldmap_core::tile::{BandKey, MIN_WARP_SEGMENTS, QuadtreeConfig, SourceId};

use crate::common::{
    TestGlobe, build_empty_snapshot, pixel_at, render_with, shared_headless_device,
};

use super::{scratch_band, single_patch_layer, upload_overlay_tile, upload_r32f_tile};

#[test]
fn split_screen_swipe_clips_direct_and_band_math_without_rebuilding_snapshot_or_zero_scissors() {
    let Some((device, queue)) = shared_headless_device() else {
        return;
    };

    let (width, height) = (161, 120);
    let config = QuadtreeConfig::geodetic(2);
    let frame = Arc::new(
        Frame::quad([(45.3, 10.0), (45.3, 10.6), (44.7, 10.6), (44.7, 10.0)]).expect("frame"),
    );
    let cam = Camera::at(45.0, 10.3, 30_000.0);
    let mut gpu_cache = GpuTileCache::new(64 * 1024 * 1024);

    // Left layer: Direct solid cyan (layer_id = 101).
    let src_direct = SourceId::new(980);
    let (_, tex_cyan) =
        upload_overlay_tile(device, queue, &mut gpu_cache, src_direct, 16, 16, |_, _| {
            [0, 230, 230, 255]
        });
    let mut direct_layer = single_patch_layer(
        &frame,
        src_direct,
        1,
        MIN_WARP_SEGMENTS,
        DrawOverlayTrack::Display,
        tex_cyan,
    );
    direct_layer.layer_id = 101;

    // Right layer: BandMath RGB solid orange (layer_id = 202).
    let src_r = SourceId::new(981);
    let src_g = SourceId::new(982);
    let src_b = SourceId::new(983);
    let (_, tex_r) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        src_r,
        BandKey::Index(0),
        16,
        16,
        |_, _| 1.0,
    );
    let (_, tex_g) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        src_g,
        BandKey::Index(0),
        16,
        16,
        |_, _| 0.5,
    );
    let (_, tex_b) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        src_b,
        BandKey::Index(0),
        16,
        16,
        |_, _| 0.0,
    );
    let bm_layer = DrawOverlayLayer {
        layer_id: 202,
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
            qa_mask: DrawQaMaskConfig::default(),
            epochs: vec![DrawBandEpoch {
                bands: vec![
                    scratch_band(&frame, src_r, 2, 512, 512, 1.0, 0.0, tex_r),
                    scratch_band(&frame, src_g, 3, 512, 512, 1.0, 0.0, tex_g),
                    scratch_band(&frame, src_b, 4, 512, 512, 1.0, 0.0, tex_b),
                ],
                qa: None,
            }],
        })),
    };

    let mut snap = build_empty_snapshot(cam, width, height, &config);
    snap.overlays.push(bm_layer);
    snap.overlays.push(direct_layer);
    snap.show_graticule = true;
    let snap = Arc::new(snap);
    let mut globe = TestGlobe::new_srgb(device);

    // 1. Mid-split (`split_t = 0.43` on odd width `161`): verify exact physical
    //    seam pixel (`split_x - 1` is cyan Direct, `split_x` is orange BandMath).
    let mid_swipe = SwipeRenderState::between_layers(0.43, Some(101), Some(202));
    let split_x = veldmap_app::render::snap_split_x(mid_swipe.split_t, width);
    let px_mid = render_with(
        &mut globe,
        device,
        queue,
        wgpu::TextureFormat::Rgba8UnormSrgb,
        RenderParams {
            width,
            height,
            snapshot: &snap,
            swipe: Some(mid_swipe),
        },
        true,
    );
    // Probe off the exact 45.0° N graticule parallel (`y = height / 2`) for
    // pure cyan/orange seam verification, and also assert the graticule renders
    // unclipped on BOTH sides of `split_x` after the trailing clipped Direct pass.
    let probe_y = height / 2 + 12;
    let left_seam = pixel_at(&px_mid, width, split_x - 1, probe_y);
    let right_seam = pixel_at(&px_mid, width, split_x, probe_y);
    assert!(
        left_seam[0] < 20 && left_seam[1] > 210 && left_seam[2] > 210,
        "pixel split_x-1 ({}) must render cyan Direct layer, got {left_seam:?}",
        split_x - 1
    );
    assert!(
        right_seam[0] > 230 && right_seam[1] > 175 && right_seam[1] < 205 && right_seam[2] < 20,
        "pixel split_x ({split_x}) must render orange BandMath layer, got {right_seam:?}"
    );
    // The 45.0° N graticule parallel at `y = height / 2` must blend visibly
    // across BOTH half-planes (confirming full-viewport scissor restore after
    // the trailing clipped Direct layer).
    let left_grat = pixel_at(&px_mid, width, split_x - 4, height / 2);
    let right_grat = pixel_at(&px_mid, width, split_x + 4, height / 2);
    assert!(
        left_grat[0] > left_seam[0] + 40,
        "graticule must remain visible on left half-plane: seam={left_seam:?}, grat={left_grat:?}"
    );
    assert!(
        right_grat[2] > right_seam[2] + 40,
        "graticule must remain visible on right half-plane: seam={right_seam:?}, grat={right_grat:?}"
    );

    // 2. Identical snapshot + identical swipe triggers 0 idle GPU re-renders.
    let _ = render_with(
        &mut globe,
        device,
        queue,
        wgpu::TextureFormat::Rgba8UnormSrgb,
        RenderParams {
            width,
            height,
            snapshot: &snap,
            swipe: Some(mid_swipe),
        },
        false,
    );

    // 3. Curtain dragged to `split_t = 1.0` on the SAME `Arc<DrawSnapshot>`:
    //    `LastRenderKey` must trigger a re-render, Direct covers full width, and
    //    BandMath has empty scissor intersection (skipped cleanly with zero wgpu error!).
    let px_full_left = render_with(
        &mut globe,
        device,
        queue,
        wgpu::TextureFormat::Rgba8UnormSrgb,
        RenderParams {
            width,
            height,
            snapshot: &snap,
            swipe: Some(SwipeRenderState::between_layers(1.0, Some(101), Some(202))),
        },
        true,
    );
    let right_at_1 = pixel_at(&px_full_left, width, (width * 3) / 4, probe_y);
    assert!(
        right_at_1[0] < 20 && right_at_1[1] > 210 && right_at_1[2] > 210,
        "at split_t=1.0 right side must show cyan Direct layer (BandMath skipped), got {right_at_1:?}"
    );

    // 4. Curtain dragged to `split_t = 0.0` on the SAME `Arc<DrawSnapshot>`:
    //    Direct has empty scissor (skipped cleanly), BandMath covers full width.
    let px_full_right = render_with(
        &mut globe,
        device,
        queue,
        wgpu::TextureFormat::Rgba8UnormSrgb,
        RenderParams {
            width,
            height,
            snapshot: &snap,
            swipe: Some(SwipeRenderState::between_layers(0.0, Some(101), Some(202))),
        },
        true,
    );
    let left_at_0 = pixel_at(&px_full_right, width, width / 4, probe_y);
    assert!(
        left_at_0[0] > 230 && left_at_0[1] > 175 && left_at_0[1] < 205 && left_at_0[2] < 20,
        "at split_t=0.0 left side must show orange BandMath layer (Direct skipped), got {left_at_0:?}"
    );
}

#[test]
fn intra_layer_epoch_swipe_zero_extra_vram_and_instant_drag_without_rebuilding_snapshot() {
    let Some((device, queue)) = shared_headless_device() else {
        return;
    };

    let (width, height) = (161, 120);
    let config = QuadtreeConfig::geodetic(2);
    let frame = Arc::new(
        Frame::quad([(45.3, 10.0), (45.3, 10.6), (44.7, 10.6), (44.7, 10.0)]).expect("frame"),
    );
    let cam = Camera::at(45.0, 10.3, 30_000.0);
    let mut gpu_cache = GpuTileCache::new(64 * 1024 * 1024);

    let (src_one, src_half, src_zero) =
        (SourceId::new(990), SourceId::new(991), SourceId::new(992));
    let (_, tex_one) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        src_one,
        BandKey::Index(0),
        16,
        16,
        |_, _| 1.0,
    );
    let (_, tex_half) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        src_half,
        BandKey::Index(0),
        16,
        16,
        |_, _| 0.5,
    );
    let (_, tex_zero) = upload_r32f_tile(
        device,
        queue,
        &mut gpu_cache,
        src_zero,
        BandKey::Index(0),
        16,
        16,
        |_, _| 0.0,
    );

    // Epoch A = cyan (0.0, 1.0, 1.0), Epoch B = orange (1.0, 0.5, 0.0).
    let make_rgb_bm = |r: Arc<_>, g: Arc<_>, b: Arc<_>, base_relaid: u64| {
        DrawOverlayContent::BandMath(Box::new(DrawBandMathLayer {
            mode: DrawBandMathMode::Rgb,
            colormap: ColormapId::Grayscale,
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
                    scratch_band(&frame, src_one, base_relaid, 512, 512, 1.0, 0.0, r),
                    scratch_band(&frame, src_half, base_relaid + 1, 512, 512, 1.0, 0.0, g),
                    scratch_band(&frame, src_zero, base_relaid + 2, 512, 512, 1.0, 0.0, b),
                ],
                qa: None,
            }],
        }))
    };

    let swipe_layer = DrawOverlayLayer {
        layer_id: 777,
        opacity: 1.0,
        content: DrawOverlayContent::TemporalEpochSwipe(Box::new(DrawTemporalEpochSwipeLayer {
            epoch_a: make_rgb_bm(
                Arc::clone(&tex_zero),
                Arc::clone(&tex_one),
                Arc::clone(&tex_one),
                10,
            ),
            epoch_b: make_rgb_bm(
                Arc::clone(&tex_one),
                Arc::clone(&tex_half),
                Arc::clone(&tex_zero),
                20,
            ),
        })),
    };

    let mut snap = build_empty_snapshot(cam, width, height, &config);
    snap.overlays.push(swipe_layer);
    let snap = Arc::new(snap);
    let mut globe = TestGlobe::new_srgb(device);
    let probe_y = height / 2 + 12;

    // 1. Mid-split (`split_t = 0.43`, normal): Left = Epoch A (cyan), Right = Epoch B (orange).
    let mid = SwipeRenderState::intra_layer_epochs(0.43, 777, false);
    let split_x = veldmap_app::render::snap_split_x(mid.split_t, width);
    let px_mid = render_with(
        &mut globe,
        device,
        queue,
        wgpu::TextureFormat::Rgba8UnormSrgb,
        RenderParams {
            width,
            height,
            snapshot: &snap,
            swipe: Some(mid),
        },
        true,
    );
    // Zero extra VRAM: reuses the exact single-epoch `3x R32Float` (12 B/px) scratch pool!
    assert_eq!(
        globe.renderer.scratch_vram_bytes(),
        (width * height * 12) as usize,
        "intra-layer Epoch A<->B swipe must allocate 0 extra VRAM beyond single-epoch scratch (12 B/px)"
    );
    let left_seam = pixel_at(&px_mid, width, split_x - 1, probe_y);
    let right_seam = pixel_at(&px_mid, width, split_x, probe_y);
    assert!(
        left_seam[0] < 20 && left_seam[1] > 230 && left_seam[2] > 230,
        "split_x-1 must show Epoch A cyan, got {left_seam:?}"
    );
    assert!(
        right_seam[0] > 230 && right_seam[1] > 175 && right_seam[1] < 205 && right_seam[2] < 20,
        "split_x must show Epoch B orange, got {right_seam:?}"
    );

    // 2. Identical snapshot + swipe -> 0 idle re-renders.
    let _ = render_with(
        &mut globe,
        device,
        queue,
        wgpu::TextureFormat::Rgba8UnormSrgb,
        RenderParams {
            width,
            height,
            snapshot: &snap,
            swipe: Some(mid),
        },
        false,
    );

    // 3. Swapped on the SAME `Arc<DrawSnapshot>`: Left = Epoch B (orange), Right = Epoch A (cyan).
    let px_swapped = render_with(
        &mut globe,
        device,
        queue,
        wgpu::TextureFormat::Rgba8UnormSrgb,
        RenderParams {
            width,
            height,
            snapshot: &snap,
            swipe: Some(SwipeRenderState::intra_layer_epochs(0.43, 777, true)),
        },
        true,
    );
    let left_swapped = pixel_at(&px_swapped, width, split_x - 1, probe_y);
    let right_swapped = pixel_at(&px_swapped, width, split_x, probe_y);
    assert!(
        left_swapped[0] > 230 && left_swapped[1] > 110 && left_swapped[2] < 20,
        "swapped split_x-1 must show Epoch B orange, got {left_swapped:?}"
    );
    assert!(
        right_swapped[0] < 20 && right_swapped[1] > 230 && right_swapped[2] > 230,
        "swapped split_x must show Epoch A cyan, got {right_swapped:?}"
    );

    // 4. Edge splits `split_t = 0.0` and `split_t = 1.0` on SAME `Arc<DrawSnapshot>` (zero wgpu errors).
    let px_0 = render_with(
        &mut globe,
        device,
        queue,
        wgpu::TextureFormat::Rgba8UnormSrgb,
        RenderParams {
            width,
            height,
            snapshot: &snap,
            swipe: Some(SwipeRenderState::intra_layer_epochs(0.0, 777, false)),
        },
        true,
    );
    let left_0 = pixel_at(&px_0, width, width / 4, probe_y);
    assert!(
        left_0[0] > 230 && left_0[2] < 20,
        "at split_t=0.0 full width must show Epoch B orange, got {left_0:?}"
    );
    let px_1 = render_with(
        &mut globe,
        device,
        queue,
        wgpu::TextureFormat::Rgba8UnormSrgb,
        RenderParams {
            width,
            height,
            snapshot: &snap,
            swipe: Some(SwipeRenderState::intra_layer_epochs(1.0, 777, false)),
        },
        true,
    );
    let right_1 = pixel_at(&px_1, width, (width * 3) / 4, probe_y);
    assert!(
        right_1[0] < 20 && right_1[1] > 230 && right_1[2] > 230,
        "at split_t=1.0 full width must show Epoch A cyan, got {right_1:?}"
    );
}
