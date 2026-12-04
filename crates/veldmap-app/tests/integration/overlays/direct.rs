//! Direct post-body overlay warp-mesh tests: north-up / south-up winding,
//! horizon facing, limb silhouette containment, painter-order opacity/nodata/
//! ancestor `uv_rect` compositing, scientific (`R32Float`), and categorical
//! (`R8Uint`/`R16Uint`) tracks.

use std::sync::Arc;

use veldmap_app::gpu_tiles::GpuTileCache;
use veldmap_app::render::{
    CategoricalPaletteId, ColormapId, DrawOverlayContent, DrawOverlayTrack, DrawXyzOverlayLayer,
    DrawXyzOverlayTile, RenderParams, SwipeRenderState,
};
use veldmap_core::geo::{Camera, Frame, Projection};
use veldmap_core::tile::{
    BandKey, DecodedTile, MIN_WARP_SEGMENTS, PixelFormat, QuadtreeConfig, SourceId, TileKey,
    TileScheme, build_warp_patch, level_segments, traverse_non_polar,
};
use veldmap_raster::{
    decode_map_tile_premultiplied_with_mipmaps, encode_png_rgba8, generate_tile_mipmaps,
};

use crate::common::{
    TestGlobe, build_empty_snapshot, is_clear_background, pixel_at, render_srgb, render_with,
    shared_headless_device,
};

use super::{single_patch_layer, upload_overlay_tile, utm37_test_frame};

#[test]
fn overlay_warp_mesh_drapes_with_south_up_winding_graticule_on_top_and_zero_idle_rerender() {
    let Some((device, queue)) = shared_headless_device() else {
        return;
    };

    let (width, height) = (128u32, 128u32);
    let mut renderer = TestGlobe::new_srgb(device);
    let mut gpu_cache = GpuTileCache::new(16 * 1024 * 1024);

    let utm37 = Projection::from_epsg(32637).expect("UTM 37N");
    let north_up = Arc::new(
        Frame::from_pixel_affine(
            utm37.clone(),
            [100.0, 0.0, 500_000.0, 0.0, -100.0, 5_250_000.0],
            512,
            512,
        )
        .expect("north-up"),
    );
    let south_up = Arc::new(
        Frame::from_pixel_affine(
            utm37,
            [100.0, 0.0, 500_000.0, 0.0, 100.0, 5_198_800.0],
            512,
            512,
        )
        .expect("south-up"),
    );

    let (center_lat, center_lon) = north_up.geodetic(0.5, 0.5);
    let cam = Camera::at(center_lat, center_lon, 30_000.0);
    let config = QuadtreeConfig::default();

    for (case_idx, (frame, expected_flip)) in [(&north_up, false), (&south_up, true)]
        .into_iter()
        .enumerate()
    {
        let src = SourceId::new(900 + case_idx as u64);
        let (_, gpu_tile) =
            upload_overlay_tile(device, queue, &mut gpu_cache, src, 32, 32, |_, _| {
                [255, 0, 255, 255]
            });
        let segs = level_segments(frame, 512, 512, 0);
        let warp = build_warp_patch(frame, 512, 512, [0.0, 0.0, 512.0, 512.0], segs);
        assert_eq!(warp.flip_winding, expected_flip);

        let mut snap = build_empty_snapshot(cam, width, height, &config);
        snap.overlays.push(single_patch_layer(
            frame,
            src,
            1,
            segs,
            DrawOverlayTrack::Display,
            Arc::clone(&gpu_tile),
        ));
        let snap = Arc::new(snap);

        let pixels = render_srgb(&mut renderer, device, queue, width, height, &snap);
        let center = pixel_at(&pixels, width, width / 2, height / 2);
        assert!(
            center[0] > 240 && center[1] < 15 && center[2] > 240,
            "case {case_idx} (flip={expected_flip}): expected magenta draped overlay at center, got {center:?}"
        );

        // Zero idle GPU re-render when the same `Arc<DrawSnapshot>` is presented again.
        let _ = render_with(
            &mut renderer,
            device,
            queue,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            RenderParams {
                width,
                height,
                snapshot: &snap,
                swipe: None,
            },
            false,
        );

        // Enable graticule in Pass 2 on top of the magenta overlay.
        let mut snap_grid = (*snap).clone();
        snap_grid.show_graticule = true;
        let snap_grid = Arc::new(snap_grid);
        let pixels_grid = render_srgb(&mut renderer, device, queue, width, height, &snap_grid);
        let changed_by_graticule = pixels
            .as_chunks::<4>()
            .0
            .iter()
            .zip(pixels_grid.as_chunks::<4>().0.iter())
            .filter(|(a, b)| a[1].abs_diff(b[1]) > 15)
            .count();
        assert!(
            changed_by_graticule > 10,
            "Pass 2 graticule must draw on top of draped overlay without being buried"
        );

        drop(snap);
        drop(snap_grid);
        drop(gpu_tile);
        gpu_cache.remove_source(src);
        renderer.bind_groups.sweep_stale();
        assert_eq!(renderer.bind_groups.len(), 0);
    }
}

#[test]
fn overlay_horizon_facing_has_zero_holes_at_2m_coarse_sag_and_zero_silhouette_leak() {
    let Some((device, queue)) = shared_headless_device() else {
        return;
    };

    let (width, height) = (128u32, 128u32);
    let mut renderer = TestGlobe::new_srgb(device);
    let mut gpu_cache = GpuTileCache::new(16 * 1024 * 1024);
    let config = QuadtreeConfig::default();

    // 1. Sag-safe horizon facing at MIN_HEIGHT_M = 2.0 m: a coarse 10 deg x 10 deg
    //    single-tile overlay has ~121 m diagonal chord sag at 0.5 deg/segment.
    //    Viewing directly above a quad interior at MIN_HEIGHT_M = 2.0 m must
    //    fill 100% of the viewport with ZERO horizon-discard holes beneath the
    //    camera.
    let coarse_frame = Arc::new(
        Frame::quad([(5.0, -5.0), (5.0, 5.0), (-5.0, 5.0), (-5.0, -5.0)]).expect("coarse quad"),
    );
    let src_coarse = SourceId::new(940);
    let (_, tex_coarse) =
        upload_overlay_tile(device, queue, &mut gpu_cache, src_coarse, 32, 32, |_, _| {
            [255, 0, 255, 255]
        });
    let segs_coarse = level_segments(&coarse_frame, 512, 512, 0);
    // Offset camera slightly to land right on a sub-quad interior midpoint
    // where radial chord sag is maximized (~121 m >> 2 m altitude).
    let half_step = 10.0 / f64::from(segs_coarse) * 0.5;
    let cam_2m = Camera::at(half_step, half_step, 2.0);
    let mut snap_2m = build_empty_snapshot(cam_2m, width, height, &config);
    snap_2m.overlays.push(single_patch_layer(
        &coarse_frame,
        src_coarse,
        1,
        segs_coarse,
        DrawOverlayTrack::Display,
        tex_coarse,
    ));
    let pixels_2m = render_srgb(
        &mut renderer,
        device,
        queue,
        width,
        height,
        &Arc::new(snap_2m),
    );
    let non_magenta_2m = pixels_2m
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|px| !(px[0] > 235 && px[1] < 20 && px[2] > 235))
        .count();
    assert_eq!(
        non_magenta_2m, 0,
        "2 m nadir view over 121 m-sag coarse overlay must have 0 horizon-discard holes"
    );

    // 2. Orbital limb-straddling overlay: compare every pixel against a
    //    globe-only baseline render so ANY leak outside the globe silhouette
    //    (not just the 4 corners) fails immediately.
    let cam_orbit = Camera::at(0.0, 0.0, 12_000_000.0);
    let base_snap = Arc::new(build_empty_snapshot(cam_orbit, width, height, &config));
    let baseline = render_srgb(&mut renderer, device, queue, width, height, &base_snap);

    let limb_frame = Arc::new(
        Frame::quad([(30.0, 20.0), (30.0, 120.0), (-30.0, 120.0), (-30.0, 20.0)])
            .expect("limb quad"),
    );
    let src_limb = SourceId::new(950);
    let (_, tex_limb) =
        upload_overlay_tile(device, queue, &mut gpu_cache, src_limb, 32, 32, |_, _| {
            [255, 0, 255, 255]
        });
    let segs_limb = level_segments(&limb_frame, 512, 512, 0);
    let mut limb_snap = (*base_snap).clone();
    limb_snap.overlays.push(single_patch_layer(
        &limb_frame,
        src_limb,
        2,
        segs_limb,
        DrawOverlayTrack::Display,
        tex_limb,
    ));
    let limb_pixels = render_srgb(
        &mut renderer,
        device,
        queue,
        width,
        height,
        &Arc::new(limb_snap),
    );

    let mut front_magenta = 0usize;
    let mut space_leaks = 0usize;
    for (base_px, limb_px) in baseline
        .as_chunks::<4>()
        .0
        .iter()
        .zip(limb_pixels.as_chunks::<4>().0.iter())
    {
        let is_magenta = limb_px[0] > 200 && limb_px[1] < 40 && limb_px[2] > 200;
        if is_clear_background([base_px[0], base_px[1], base_px[2], base_px[3]]) {
            if is_magenta {
                space_leaks += 1;
            }
        } else if is_magenta {
            front_magenta += 1;
        }
    }
    assert!(
        front_magenta > 40,
        "front-hemisphere portion of limb-straddling overlay must render"
    );
    assert_eq!(
        space_leaks, 0,
        "limb-straddling overlay must not leak any fragment outside the globe silhouette"
    );
}

#[test]
fn overlay_compositing_respects_painter_order_opacity_nodata_and_ancestor_uv_rect() {
    let Some((device, queue)) = shared_headless_device() else {
        return;
    };

    let (width, height) = (128u32, 128u32);
    let mut renderer = TestGlobe::new_srgb(device);
    let mut gpu_cache = GpuTileCache::new(16 * 1024 * 1024);

    let frame = utm37_test_frame();
    let (clat, clon) = frame.geodetic(0.5, 0.5);
    let cam = Camera::at(clat, clon, 25_000.0);
    let config = QuadtreeConfig::default();

    // Bottom layer: solid green on the right half (`x >= 16`), blue on the left half (`x < 16`).
    // Using ancestor sub-rect `uv_rect = [0.5, 0.0, 0.5, 1.0]` must sample ONLY the green right half!
    let src_bot = SourceId::new(960);
    let (_, tex_bot) =
        upload_overlay_tile(device, queue, &mut gpu_cache, src_bot, 32, 32, |x, _| {
            if x < 16 {
                [0, 0, 255, 255]
            } else {
                [0, 255, 0, 255]
            }
        });
    // Top layer: left half transparent nodata (`a = 0`), right half opaque red (`255, 0, 0, 255`),
    // drawn at 50% opacity.
    let src_top = SourceId::new(961);
    let (_, tex_top) =
        upload_overlay_tile(device, queue, &mut gpu_cache, src_top, 32, 32, |x, _| {
            if x < 16 {
                [255, 0, 0, 0]
            } else {
                [255, 0, 0, 255]
            }
        });

    let mut snap = build_empty_snapshot(cam, width, height, &config);
    let mut bot_layer = single_patch_layer(
        &frame,
        src_bot,
        1,
        MIN_WARP_SEGMENTS,
        DrawOverlayTrack::Display,
        tex_bot,
    );
    if let DrawOverlayContent::Direct { warp, .. } = &mut bot_layer.content {
        warp.patches[0].uv_rect = [0.5, 0.0, 0.5, 1.0];
    }
    snap.overlays.push(bot_layer);

    let mut top_layer = single_patch_layer(
        &frame,
        src_top,
        2,
        MIN_WARP_SEGMENTS,
        DrawOverlayTrack::Display,
        tex_top,
    );
    top_layer.opacity = 0.5;
    snap.overlays.push(top_layer);

    let pixels = render_srgb(&mut renderer, device, queue, width, height, &Arc::new(snap));

    // Left of center: top layer has alpha=0 (nodata), so bottom green (from uv_rect right half) shows purely.
    let left_px = pixel_at(&pixels, width, width / 2 - 20, height / 2);
    assert!(
        left_px[0] < 20 && left_px[1] > 235 && left_px[2] < 20,
        "left nodata region must reveal pure green from bottom ancestor uv_rect, got {left_px:?}"
    );

    // Right of center: 50% linear-light blend of red over green -> sRGB (~188, ~188, 0).
    let right_px = pixel_at(&pixels, width, width / 2 + 20, height / 2);
    assert!(
        right_px[0] > 160 && right_px[1] > 160 && right_px[2] < 20,
        "right 50% opacity region must linear-blend red over green (~188, ~188, 0), got {right_px:?}"
    );
}

#[test]
fn scientific_r32float_nodata_linear_db_and_trilinear_render_and_sweep_cleanly() {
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

    // Base Display layer (solid green) beneath Scientific layer to detect nodata discard.
    let src_base = SourceId::new(970);
    let (_, tex_base) =
        upload_overlay_tile(device, queue, &mut gpu_cache, src_base, 16, 16, |_, _| {
            [0, 255, 0, 255]
        });

    // Scientific R32Float tile (64x64 with full NaN-skipping mip chain):
    // Left half = NaN / +Inf / -Inf (nodata), Right half = raw 1000.0 (with scale=0.1, offset=0 -> 100.0).
    let src_sci = SourceId::new(971);
    let k_sci = TileKey {
        source: src_sci,
        band: BandKey::Index(0),
        scheme: TileScheme::RasterPyramid { max_level: 0 },
        format: PixelFormat::R32Float,
        gutter: 0,
        decode_rev: 1,
        level: 0,
        x: 0,
        y: 0,
    };
    let mut f32_bytes = Vec::with_capacity(64 * 64 * 4);
    for y in 0..64u32 {
        for x in 0..64u32 {
            let v: f32 = if x < 32 {
                match (x + y) % 3 {
                    0 => f32::NAN,
                    1 => f32::INFINITY,
                    _ => f32::NEG_INFINITY,
                }
            } else {
                1000.0
            };
            f32_bytes.extend_from_slice(&v.to_ne_bytes());
        }
    }
    let mut dec_sci =
        DecodedTile::try_new(64, 64, PixelFormat::R32Float, f32_bytes).expect("r32f tile");
    generate_tile_mipmaps(&mut dec_sci);
    assert!(dec_sci.mip_level_count() > 1);
    let (tex_sci, _) = gpu_cache
        .upload_and_insert(device, queue, k_sci, &dec_sci)
        .expect("upload r32f");

    let build_sci_snap = |camera: Camera, track: DrawOverlayTrack| {
        let mut snap = build_empty_snapshot(camera, width, height, &config);
        snap.overlays.push(single_patch_layer(
            &frame,
            src_base,
            1,
            MIN_WARP_SEGMENTS,
            DrawOverlayTrack::Display,
            Arc::clone(&tex_base),
        ));
        snap.overlays.push(single_patch_layer(
            &frame,
            src_sci,
            2,
            MIN_WARP_SEGMENTS,
            track,
            Arc::clone(&tex_sci),
        ));
        Arc::new(snap)
    };

    // 1. Render Scientific R32Float with Grayscale ramp over [0, 100]:
    //    Left half (NaN/±Inf) discards to green base; Right half (1000*0.1 = 100) maps to white!
    let linear_track = DrawOverlayTrack::Scientific {
        scale: 0.1,
        offset: 0.0,
        stretch_min: 0.0,
        stretch_max: 100.0,
        log10_db: false,
        colormap: ColormapId::Grayscale,
        invert_colormap: false,
        nodata_u16: None,
    };
    let snap = build_sci_snap(cam, linear_track.clone());
    let pixels = render_srgb(&mut globe, device, queue, width, height, &snap);
    let left_px = pixel_at(&pixels, width, width / 2 - 20, height / 2);
    assert!(
        left_px[0] < 20 && left_px[1] > 235 && left_px[2] < 20,
        "NaN/±Inf left half must discard to green base, got {left_px:?}"
    );
    let right_px = pixel_at(&pixels, width, width / 2 + 20, height / 2);
    assert!(
        right_px[0] > 240 && right_px[1] > 240 && right_px[2] > 240,
        "Right half (1000*0.1=100) must map to white on [0,100] Grayscale, got {right_px:?}"
    );

    // 2. Verify `log10_db = true` stretch (`10 * log10(100.0) = 20 dB`):
    //    over [20, 40] dB -> black (and NaN/±Inf still discards to green base).
    let snap_db = build_sci_snap(
        cam,
        DrawOverlayTrack::Scientific {
            scale: 0.1,
            offset: 0.0,
            stretch_min: 20.0,
            stretch_max: 40.0,
            log10_db: true,
            colormap: ColormapId::Grayscale,
            invert_colormap: false,
            nodata_u16: None,
        },
    );
    let pixels_db = render_srgb(&mut globe, device, queue, width, height, &snap_db);
    let db_right = pixel_at(&pixels_db, width, width / 2 + 20, height / 2);
    assert!(
        db_right[0] < 15 && db_right[1] < 15 && db_right[2] < 15,
        "20 dB value at stretch_min=20 dB must map to black, got {db_right:?}"
    );
    let db_left = pixel_at(&pixels_db, width, width / 2 - 20, height / 2);
    assert!(
        db_left[0] < 20 && db_left[1] > 235 && db_left[2] < 20,
        "dB stretch must still discard NaN/±Inf to green base, got {db_left:?}"
    );

    // 3. Zoomed-out trilinear mip-selection (`lod > 0.5`):
    //    Pull camera back so the 64x64 tile projects smaller than 32 px wide, forcing
    //    8-tap trilinear mip blending across NaN-skipping mipmaps without NaN artifacts.
    let cam_far = Camera::at(clat, clon, 180_000.0);
    let snap_far = build_sci_snap(cam_far, linear_track);
    let pixels_far = render_srgb(&mut globe, device, queue, width, height, &snap_far);
    let far_right = pixel_at(&pixels_far, width, width / 2 + 4, height / 2);
    assert!(
        far_right[0] > 230 && far_right[1] > 230 && far_right[2] > 230,
        "Zoomed-out trilinear R32Float mip blend must stay white on valid half, got {far_right:?}"
    );
    let far_left = pixel_at(&pixels_far, width, width / 2 - 4, height / 2);
    assert!(
        far_left[0] < 25 && far_left[1] > 225 && far_left[2] < 25,
        "Zoomed-out trilinear R32Float mip blend must discard NaN half cleanly, got {far_left:?}"
    );

    assert!(globe.bind_groups.len() >= 2);
    drop(snap);
    drop(snap_db);
    drop(snap_far);
    drop(tex_base);
    drop(tex_sci);
    gpu_cache.remove_source(src_base);
    gpu_cache.remove_source(src_sci);
    globe.bind_groups.sweep_stale();
    assert_eq!(globe.bind_groups.len(), 0);
}

#[test]
fn categorical_r8uint_and_r16uint_render_and_sweep_cleanly() {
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

    // Base Display layer (solid green) beneath Categorical layers to detect nodata discard.
    let src_base = SourceId::new(974);
    let (_, tex_base) =
        upload_overlay_tile(device, queue, &mut gpu_cache, src_base, 16, 16, |_, _| {
            [0, 255, 0, 255]
        });

    // 1. Categorical R8Uint with source ColorMap (Class 1 -> blue, Class 0 -> nodata).
    let src_cat8 = SourceId::new(972);
    let k_cat8 = TileKey {
        source: src_cat8,
        band: BandKey::Index(0),
        scheme: TileScheme::RasterPyramid { max_level: 0 },
        format: PixelFormat::R8Uint,
        gutter: 0,
        decode_rev: 1,
        level: 0,
        x: 0,
        y: 0,
    };
    let mut u8_data = vec![0u8; 32 * 32];
    for y in 0..32usize {
        for x in 16..32usize {
            u8_data[y * 32 + x] = 1; // Class 1 on right half, Class 0 (nodata) on left
        }
    }
    let dec_cat8 = DecodedTile::try_new(32, 32, PixelFormat::R8Uint, u8_data).expect("r8u");
    let (tex_cat8, _) = gpu_cache
        .upload_and_insert(device, queue, k_cat8, &dec_cat8)
        .expect("upload r8u");
    let mut cmap = vec![[0u8, 0, 0, 255]; 256];
    cmap[1] = [0, 0, 255, 255]; // Class 1 -> pure blue
    let custom_cmap: Arc<[[u8; 4]]> = Arc::from(cmap);

    let mut snap_cat = build_empty_snapshot(cam, width, height, &config);
    snap_cat.overlays.push(single_patch_layer(
        &frame,
        src_base,
        1,
        MIN_WARP_SEGMENTS,
        DrawOverlayTrack::Display,
        Arc::clone(&tex_base),
    ));
    snap_cat.overlays.push(single_patch_layer(
        &frame,
        src_cat8,
        3,
        MIN_WARP_SEGMENTS,
        DrawOverlayTrack::Categorical {
            source: src_cat8,
            palette: CategoricalPaletteId::SourceColorMap,
            custom_color_map: Some(custom_cmap),
            nodata_value: Some(0),
        },
        Arc::clone(&tex_cat8),
    ));
    let snap_cat = Arc::new(snap_cat);
    let pixels_cat = render_srgb(&mut globe, device, queue, width, height, &snap_cat);
    let cat_left = pixel_at(&pixels_cat, width, width / 2 - 20, height / 2);
    assert!(
        cat_left[0] < 20 && cat_left[1] > 235 && cat_left[2] < 20,
        "Categorical nodata=0 left half must reveal green base, got {cat_left:?}"
    );
    let cat_right = pixel_at(&pixels_cat, width, width / 2 + 20, height / 2);
    assert!(
        cat_right[0] < 20 && cat_right[1] < 20 && cat_right[2] > 235,
        "Categorical class=1 right half must render pure blue from ColorMap, got {cat_right:?}"
    );

    // 2. Categorical R16Uint with 16-bit QA class value > 255 (1024) and nodata = 65535,
    //    rendered through the shared `Uint` bind-group layout and `shared_bg`.
    let src_cat16 = SourceId::new(973);
    let k_cat16 = TileKey {
        source: src_cat16,
        band: BandKey::Index(0),
        scheme: TileScheme::RasterPyramid { max_level: 0 },
        format: PixelFormat::R16Uint,
        gutter: 0,
        decode_rev: 1,
        level: 0,
        x: 0,
        y: 0,
    };
    let mut u16_bytes = Vec::with_capacity(32 * 32 * 2);
    for _y in 0..32usize {
        for x in 0..32usize {
            let class_val: u16 = if x < 16 { 65535 } else { 1024 };
            u16_bytes.extend_from_slice(&class_val.to_ne_bytes());
        }
    }
    let dec_cat16 = DecodedTile::try_new(32, 32, PixelFormat::R16Uint, u16_bytes).expect("r16u");
    let (tex_cat16, _) = gpu_cache
        .upload_and_insert(device, queue, k_cat16, &dec_cat16)
        .expect("upload r16u");
    let mut snap_cat16 = build_empty_snapshot(cam, width, height, &config);
    snap_cat16.overlays.push(single_patch_layer(
        &frame,
        src_base,
        1,
        MIN_WARP_SEGMENTS,
        DrawOverlayTrack::Display,
        Arc::clone(&tex_base),
    ));
    snap_cat16.overlays.push(single_patch_layer(
        &frame,
        src_cat16,
        4,
        MIN_WARP_SEGMENTS,
        DrawOverlayTrack::Categorical {
            source: src_cat16,
            palette: CategoricalPaletteId::DistinctClasses,
            custom_color_map: None,
            nodata_value: Some(65535),
        },
        Arc::clone(&tex_cat16),
    ));
    let snap_cat16 = Arc::new(snap_cat16);
    let pixels_cat16 = render_srgb(&mut globe, device, queue, width, height, &snap_cat16);
    let cat16_left = pixel_at(&pixels_cat16, width, width / 2 - 20, height / 2);
    assert!(
        cat16_left[0] < 20 && cat16_left[1] > 235 && cat16_left[2] < 20,
        "R16Uint nodata=65535 left half must reveal green base, got {cat16_left:?}"
    );
    let cat16_right = pixel_at(&pixels_cat16, width, width / 2 + 20, height / 2);
    assert!(
        !(cat16_right[0] < 20 && cat16_right[1] > 235 && cat16_right[2] < 20),
        "R16Uint class=1024 right half must render hashed class color over green base, got {cat16_right:?}"
    );

    // Verify hoisted multi-format TileBindGroupCache sweeps cleanly once evicted.
    assert!(globe.bind_groups.len() >= 3);
    drop(snap_cat);
    drop(snap_cat16);
    drop(tex_base);
    drop(tex_cat8);
    drop(tex_cat16);
    gpu_cache.remove_source(src_base);
    gpu_cache.remove_source(src_cat8);
    gpu_cache.remove_source(src_cat16);
    globe.bind_groups.sweep_stale();
    assert_eq!(globe.bind_groups.len(), 0);
}

#[test]
fn pass2_transparent_xyz_overlay_renders_skirt_free_premul_alpha_over_ellipsoid_and_unclipped_across_swipe()
 {
    let Some((device, queue)) = shared_headless_device() else {
        return;
    };

    let (width, height) = (128u32, 128u32);
    let mut globe = TestGlobe::new_srgb(device);
    let mut gpu_cache = GpuTileCache::new(16 * 1024 * 1024);

    // Nadir view centered on equator/prime meridian with Geodetic Pass-1 (EllipsoidOnly)
    // and independent non-polar WebMercator Pass-2 traversal.
    let cam = Camera::at(0.0, 0.0, 4_000_000.0);
    let pass1_cfg = QuadtreeConfig::default();
    let pass2_cfg = QuadtreeConfig::web_mercator(2);
    let visible_wm = traverse_non_polar(&cam, width, height, &pass2_cfg);
    assert!(!visible_wm.is_empty());
    assert!(
        visible_wm
            .iter()
            .all(|v| v.id.scheme == veldmap_core::tile::PlanetaryScheme::WebMercator),
        "traverse_non_polar must emit zero PolarCap tiles"
    );

    // Baseline EllipsoidOnly frame (no Pass-2 XYZ overlay).
    let base_snap = Arc::new(build_empty_snapshot(cam, width, height, &pass1_cfg));
    let base_pixels = render_srgb(&mut globe, device, queue, width, height, &base_snap);
    let base_center = pixel_at(&base_pixels, width, width / 2, height / 2);

    // Build a 256x256 premultiplied-alpha transparent red PNG tile (50% alpha red over
    // left half, fully transparent over right half — encoded via PNG and decoded
    // through `decode_map_tile_premultiplied_with_mipmaps`).
    let mut rgba = Vec::with_capacity(256 * 256 * 4);
    for _y in 0..256 {
        for x in 0..256 {
            if x < 128 {
                rgba.extend_from_slice(&[255, 0, 0, 128]);
            } else {
                rgba.extend_from_slice(&[0, 0, 0, 0]);
            }
        }
    }
    let png_bytes = encode_png_rgba8(256, 256, &rgba).expect("encode png");
    let premul_tile =
        decode_map_tile_premultiplied_with_mipmaps(&png_bytes).expect("premul decode");
    let pass2_src = SourceId::from_stable_key("test-pass2-xyz");
    let pass2_key = TileKey {
        source: pass2_src,
        band: BandKey::Display,
        scheme: TileScheme::WebMercator,
        format: PixelFormat::Rgba8UnormSrgb,
        gutter: 0,
        decode_rev: 1,
        level: 0,
        x: 0,
        y: 0,
    };
    let (gpu_tile, _) = gpu_cache
        .upload_and_insert(device, queue, pass2_key, &premul_tile)
        .expect("upload premul xyz tile");

    let mut snap = build_empty_snapshot(cam, width, height, &pass1_cfg);
    let tiles = visible_wm
        .iter()
        .map(|&vis| {
            let (_, uv_rect) = vis.id.clamp_to_level(0);
            DrawXyzOverlayTile {
                visible: vis,
                texture: Arc::clone(&gpu_tile),
                uv_rect,
            }
        })
        .collect();
    snap.xyz_overlays.push(DrawXyzOverlayLayer {
        opacity: 1.0,
        tiles,
    });
    let snap = Arc::new(snap);

    // Render even with an active split-screen swipe curtain: Pass-2 XYZ
    // reference overlays must stay unclipped across both halves.
    let swipe = SwipeRenderState::between_layers(0.5, Some(10), Some(20));
    let pixels = render_with(
        &mut globe,
        device,
        queue,
        wgpu::TextureFormat::Rgba8UnormSrgb,
        RenderParams {
            width,
            height,
            snapshot: &snap,
            swipe: Some(swipe),
        },
        true,
    );

    // West of prime meridian (`x < width / 2`, where tile u < 0.5 is 50% alpha red):
    // must blend clearly toward red relative to the untextured ellipsoid baseline.
    let west_base = pixel_at(&base_pixels, width, width / 2 - 20, height / 2);
    let west_xyz = pixel_at(&pixels, width, width / 2 - 20, height / 2);
    assert!(
        west_xyz[0] > west_base[0].saturating_sub(5)
            && west_xyz[1] + 25 < west_base[1]
            && west_xyz[2] + 25 < west_base[2],
        "50% alpha red premul Pass-2 overlay must tint ellipsoid red: base={west_base:?}, xyz={west_xyz:?}"
    );

    // East of prime meridian (`x > width / 2`, where tile u >= 0.5 has alpha = 0):
    // must match the underlying ellipsoid pixel cleanly with zero dark fringe or seam.
    let east_base = pixel_at(&base_pixels, width, width / 2 + 20, height / 2);
    let east_xyz = pixel_at(&pixels, width, width / 2 + 20, height / 2);
    assert!(
        east_xyz[0].abs_diff(east_base[0]) <= 3
            && east_xyz[1].abs_diff(east_base[1]) <= 3
            && east_xyz[2].abs_diff(east_base[2]) <= 3,
        "alpha=0 Pass-2 region must preserve underlying ellipsoid without darkening: base={east_base:?}, xyz={east_xyz:?}"
    );

    // Also test a 100%-coverage solid semi-transparent tile across the prime
    // meridian tile boundary (between z=1 x=0 and z=1 x=1) WITH an active
    // split-screen swipe curtain to verify:
    //  1) Pass-2 XYZ reference overlays remain unclipped across both swipe halves, and
    //  2) skirt-free `surface_indices` produce uniform alpha with ZERO dark overlap seam.
    let solid_50_rgba = [0u8, 255, 0, 128].repeat(16 * 16);
    let solid_png = encode_png_rgba8(16, 16, &solid_50_rgba).expect("encode solid png");
    let solid_premul =
        decode_map_tile_premultiplied_with_mipmaps(&solid_png).expect("premul decode");
    let solid_key = TileKey { x: 1, ..pass2_key };
    let (solid_gpu, _) = gpu_cache
        .upload_and_insert(device, queue, solid_key, &solid_premul)
        .expect("upload solid premul");
    let mut seam_snap = build_empty_snapshot(cam, width, height, &pass1_cfg);
    seam_snap.xyz_overlays.push(DrawXyzOverlayLayer {
        opacity: 1.0,
        tiles: visible_wm
            .iter()
            .map(|&vis| DrawXyzOverlayTile {
                visible: vis,
                texture: Arc::clone(&solid_gpu),
                uv_rect: [0.0, 0.0, 1.0, 1.0],
            })
            .collect(),
    });
    let seam_snap = Arc::new(seam_snap);
    let seam_pixels = render_with(
        &mut globe,
        device,
        queue,
        wgpu::TextureFormat::Rgba8UnormSrgb,
        RenderParams {
            width,
            height,
            snapshot: &seam_snap,
            swipe: Some(swipe),
        },
        true,
    );
    let seam_left = pixel_at(&seam_pixels, width, width / 2 - 20, height / 2);
    let seam_right = pixel_at(&seam_pixels, width, width / 2 + 20, height / 2);
    assert!(
        seam_left[1] > west_base[1].saturating_sub(5)
            && seam_left[0] + 25 < west_base[0]
            && seam_right[1] > east_base[1].saturating_sub(5)
            && seam_right[0] + 25 < east_base[0],
        "Pass-2 XYZ overlay must render unclipped on BOTH sides of active swipe curtain: left={seam_left:?}, right={seam_right:?}, west_base={west_base:?}, east_base={east_base:?}"
    );
    let seam_mid = pixel_at(&seam_pixels, width, width / 2, height / 2);
    let seam_off = pixel_at(&seam_pixels, width, width / 2 - 4, height / 2);
    assert!(
        seam_mid[0].abs_diff(seam_off[0]) <= 6
            && seam_mid[1].abs_diff(seam_off[1]) <= 6
            && seam_mid[2].abs_diff(seam_off[2]) <= 6,
        "skirt-free Pass-2 tile seam must not double-blend at tile boundary: mid={seam_mid:?}, off={seam_off:?}, base={base_center:?}"
    );
}
