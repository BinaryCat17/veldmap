//! Headless offscreen `wgpu` smoke tests for analytical terrain relief
//! (`Hillshade` Normal + Multiply drape, `Slope`, `Aspect`, `carrier_level`
//! scaling, and two-tile `gutter = 1` seam continuity).

use std::sync::Arc;

use veldmap_app::gpu_tiles::{GpuTile, GpuTileCache};
use veldmap_app::render::{
    ColormapId, DrawOverlayContent, DrawOverlayLayer, DrawOverlayPatch, DrawOverlayTrack,
    OverlayMeshKey, OverlayVertexLayout, ReliefBlendMode, ReliefMode, WarpPatchSet,
};
use veldmap_core::geo::{Camera, Frame, Projection};
use veldmap_core::tile::{
    BandKey, CarrierLayout, DecodedTile, MIN_WARP_SEGMENTS, PixelFormat, QuadtreeConfig, SourceId,
    TileKey, TileScheme, cell_image_rect, cell_uv_rect,
};

use super::upload_overlay_tile;
use crate::common::{
    TestGlobe, build_empty_snapshot, pixel_at, render_srgb, shared_headless_device,
};

#[expect(
    clippy::too_many_arguments,
    reason = "Concise headless GPU helper for uploading guttered 1-mip R32Float relief tiles."
)]
fn upload_r32f_gutter1_tile(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    cache: &mut GpuTileCache,
    source: SourceId,
    max_level: u8,
    level: u8,
    tx: u32,
    ty: u32,
    valid_w: u32,
    valid_h: u32,
    mut val_fn: impl FnMut(i32, i32) -> f32,
) -> (TileKey, Arc<GpuTile>) {
    let key = TileKey {
        source,
        band: BandKey::Index(0),
        scheme: TileScheme::RasterPyramid { max_level },
        format: PixelFormat::R32Float,
        gutter: 1,
        decode_rev: 1,
        level,
        x: tx,
        y: ty,
    };
    let w = valid_w + 2;
    let h = valid_h + 2;
    let mut bytes = Vec::with_capacity((w * h * 4) as usize);
    for dy in 0..h {
        for dx in 0..w {
            let v = val_fn(dx as i32 - 1, dy as i32 - 1);
            bytes.extend_from_slice(&v.to_ne_bytes());
        }
    }
    let decoded =
        DecodedTile::try_with_valid_region(w, h, valid_w, valid_h, 1, PixelFormat::R32Float, bytes)
            .expect("gutter=1 decoded tile");
    assert_eq!(decoded.mip_level_count(), 1);
    let (gpu_tile, _) = cache
        .upload_and_insert(device, queue, key, &decoded)
        .expect("upload gutter=1 tile");
    (key, gpu_tile)
}

#[test]
fn headless_relief_hillshade_multiply_slope_aspect_and_gutter1_seam_continuity() {
    let Some((device, queue)) = shared_headless_device() else {
        return;
    };

    let mut globe = TestGlobe::new_srgb(device);
    let mut cache = GpuTileCache::new(32 * 1024 * 1024);
    let utm37 = Projection::from_epsg(32637).expect("UTM 37N");
    let frame = Arc::new(
        Frame::from_pixel_affine(
            utm37,
            [100.0, 0.0, 500_000.0, 0.0, -100.0, 5_250_000.0],
            64,
            64,
        )
        .expect("64x64 UTM 37N frame"),
    );
    let (center_lat, center_lon) = frame.geodetic(0.5, 0.5);
    let cam = Camera::at(center_lat, center_lon, 4_000.0);
    let (width, height) = (128u32, 128u32);
    let config = QuadtreeConfig::default();

    // 1) East-rising 45 deg linear ramp (100 m GSD -> +100 m per +1 px East) -> faces West (270 deg).
    let src_dem = SourceId::from_stable_key("relief-ramp-dem");
    let (_, tex_ramp) = upload_r32f_gutter1_tile(
        device,
        queue,
        &mut cache,
        src_dem,
        0,
        0,
        0,
        0,
        64,
        64,
        |x, y| {
            if !(0..64).contains(&x) || !(0..64).contains(&y) {
                f32::NAN
            } else {
                500.0 + (x as f32) * 100.0
            }
        },
    );
    let uv_ramp = [1.0 / 66.0, 1.0 / 66.0, 64.0 / 66.0, 64.0 / 66.0];
    let make_relief_layer = |track: DrawOverlayTrack| DrawOverlayLayer {
        layer_id: 42,
        opacity: 1.0,
        content: DrawOverlayContent::Direct {
            track,
            warp: WarpPatchSet {
                frame: Arc::clone(&frame),
                image_width: 64,
                image_height: 64,
                segments: MIN_WARP_SEGMENTS,
                patches: vec![DrawOverlayPatch {
                    mesh_key: OverlayMeshKey {
                        source: src_dem,
                        relaid: 1,
                        level: 0,
                        x: 0,
                        y: 0,
                        layout: OverlayVertexLayout::Relief,
                    },
                    cell_rect: [0.0, 0.0, 64.0, 64.0],
                    uv_rect: uv_ramp,
                    carrier_level: 0,
                    texture: Arc::clone(&tex_ramp),
                }],
            },
        },
    };

    // Sun from West (270 deg, 45 deg alt) hits West-facing 45 deg slope straight on -> bright.
    let mut snap_lit = build_empty_snapshot(cam, width, height, &config);
    snap_lit
        .overlays
        .push(make_relief_layer(DrawOverlayTrack::Relief {
            scale: 1.0,
            offset: 0.0,
            mode: ReliefMode::Hillshade,
            blend_mode: ReliefBlendMode::Normal,
            sun_azimuth_deg: 270.0,
            sun_altitude_deg: 45.0,
            z_factor: 1.0,
            slope_max_deg: 45.0,
            colormap: ColormapId::Inferno,
            invert_colormap: false,
        }));
    let lit_px = render_srgb(
        &mut globe,
        device,
        queue,
        width,
        height,
        &Arc::new(snap_lit),
    );
    let lit_c = pixel_at(&lit_px, width, width / 2, height / 2);

    // Sun from East (90 deg, 45 deg alt) grazes West-facing 45 deg slope -> deep shadow.
    let mut snap_shadow = build_empty_snapshot(cam, width, height, &config);
    snap_shadow
        .overlays
        .push(make_relief_layer(DrawOverlayTrack::Relief {
            scale: 1.0,
            offset: 0.0,
            mode: ReliefMode::Hillshade,
            blend_mode: ReliefBlendMode::Normal,
            sun_azimuth_deg: 90.0,
            sun_altitude_deg: 45.0,
            z_factor: 1.0,
            slope_max_deg: 45.0,
            colormap: ColormapId::Inferno,
            invert_colormap: false,
        }));
    let shadow_px = render_srgb(
        &mut globe,
        device,
        queue,
        width,
        height,
        &Arc::new(snap_shadow),
    );
    let shadow_c = pixel_at(&shadow_px, width, width / 2, height / 2);
    assert!(
        lit_c[0] > 230 && shadow_c[0] < 35,
        "Hillshade sun-facing ({lit_c:?}) must be much brighter than shadowed ({shadow_c:?})"
    );

    // 2) Linear-light Multiply hillshade draped over a solid red-orange orthophoto:
    //    shadowed ramp darkens the orthophoto cleanly without desaturating its hue.
    let src_ortho = SourceId::from_stable_key("relief-ortho");
    let (_, tex_ortho) = upload_overlay_tile(device, queue, &mut cache, src_ortho, 8, 8, |_, _| {
        [220, 110, 40, 255]
    });
    let mut snap_mul = build_empty_snapshot(cam, width, height, &config);
    snap_mul.overlays.push(DrawOverlayLayer {
        layer_id: 2,
        opacity: 1.0,
        content: DrawOverlayContent::Direct {
            track: DrawOverlayTrack::Display,
            warp: WarpPatchSet {
                frame: Arc::clone(&frame),
                image_width: 64,
                image_height: 64,
                segments: MIN_WARP_SEGMENTS,
                patches: vec![DrawOverlayPatch {
                    mesh_key: OverlayMeshKey {
                        source: src_ortho,
                        relaid: 2,
                        level: 0,
                        x: 0,
                        y: 0,
                        layout: OverlayVertexLayout::Standard,
                    },
                    cell_rect: [0.0, 0.0, 64.0, 64.0],
                    uv_rect: [0.0, 0.0, 1.0, 1.0],
                    carrier_level: 0,
                    texture: Arc::clone(&tex_ortho),
                }],
            },
        },
    });
    snap_mul
        .overlays
        .push(make_relief_layer(DrawOverlayTrack::Relief {
            scale: 1.0,
            offset: 0.0,
            mode: ReliefMode::Hillshade,
            blend_mode: ReliefBlendMode::Multiply,
            sun_azimuth_deg: 90.0,
            sun_altitude_deg: 45.0,
            z_factor: 1.0,
            slope_max_deg: 45.0,
            colormap: ColormapId::Inferno,
            invert_colormap: false,
        }));
    let mul_px = render_srgb(
        &mut globe,
        device,
        queue,
        width,
        height,
        &Arc::new(snap_mul),
    );
    let mul_c = pixel_at(&mul_px, width, width / 2, height / 2);
    assert!(
        mul_c[0] < 160 && mul_c[0] > mul_c[1] && mul_c[1] > mul_c[2],
        "Multiply shadowed hillshade must darken underlying orthophoto while preserving hue: {mul_c:?}"
    );

    // 3) Slope mode & Aspect mode render cleanly without panics/NaN artifacts.
    let mut snap_slope = build_empty_snapshot(cam, width, height, &config);
    snap_slope
        .overlays
        .push(make_relief_layer(DrawOverlayTrack::Relief {
            scale: 1.0,
            offset: 0.0,
            mode: ReliefMode::Slope,
            blend_mode: ReliefBlendMode::Normal,
            sun_azimuth_deg: 315.0,
            sun_altitude_deg: 45.0,
            z_factor: 1.0,
            slope_max_deg: 45.0,
            colormap: ColormapId::Inferno,
            invert_colormap: false,
        }));
    let slope_px = render_srgb(
        &mut globe,
        device,
        queue,
        width,
        height,
        &Arc::new(snap_slope),
    );
    let slope_c = pixel_at(&slope_px, width, width / 2, height / 2);
    // 45 deg slope at slope_max_deg = 45 -> top of Inferno colormap (bright pale yellow).
    assert!(
        slope_c[0] > 200 && slope_c[1] > 180,
        "45 deg slope should hit top of Inferno LUT, got {slope_c:?}"
    );

    let mut snap_aspect = build_empty_snapshot(cam, width, height, &config);
    snap_aspect
        .overlays
        .push(make_relief_layer(DrawOverlayTrack::Relief {
            scale: 1.0,
            offset: 0.0,
            mode: ReliefMode::Aspect,
            blend_mode: ReliefBlendMode::Normal,
            sun_azimuth_deg: 315.0,
            sun_altitude_deg: 45.0,
            z_factor: 1.0,
            slope_max_deg: 45.0,
            colormap: ColormapId::Inferno,
            invert_colormap: false,
        }));
    let aspect_px = render_srgb(
        &mut globe,
        device,
        queue,
        width,
        height,
        &Arc::new(snap_aspect),
    );
    let aspect_c = pixel_at(&aspect_px, width, width / 2, height / 2);
    // West-facing (270 deg) maps to purple/violet hue (high B, low G).
    assert!(
        aspect_c[2] > aspect_c[1] + 40,
        "270 deg West aspect should render purple/violet, got {aspect_c:?}"
    );

    // 4) Two-tile `gutter = 1` seam continuity across tile (0,0) | tile (1,0) of a 1024x512 DEM.
    let utm37 = Projection::from_epsg(32637).expect("UTM 37N");
    let frame_2t = Arc::new(
        Frame::from_pixel_affine(
            utm37,
            [50.0, 0.0, 500_000.0, 0.0, -50.0, 5_250_000.0],
            1024,
            512,
        )
        .expect("2-tile UTM frame"),
    );
    let (seam_lat, seam_lon) = frame_2t.geodetic(0.5, 0.5);
    let cam_seam = Camera::at(seam_lat, seam_lon, 8_000.0);
    let src_seam = SourceId::from_stable_key("relief-seam-dem");
    let ramp = |gx: i32, gy: i32| -> f32 {
        if !(0..1024).contains(&gx) || !(0..512).contains(&gy) {
            f32::NAN
        } else {
            // Smooth 30 deg diagonal ramp across the exact x = 512 tile seam.
            1000.0 + (gx as f32) * 20.0 + (gy as f32) * 15.0
        }
    };
    let (k0, t0) = upload_r32f_gutter1_tile(
        device, queue, &mut cache, src_seam, 1, 0, 0, 0, 512, 512, &ramp,
    );
    let (k1, t1) = upload_r32f_gutter1_tile(
        device,
        queue,
        &mut cache,
        src_seam,
        1,
        0,
        1,
        0,
        512,
        512,
        |lx, ly| ramp(512 + lx, ly),
    );
    let c0 = cell_image_rect(0, 0, 0, 1024, 512);
    let c1 = cell_image_rect(1, 0, 0, 1024, 512);
    let layout = CarrierLayout {
        width: 514,
        height: 514,
        valid_w: 512,
        valid_h: 512,
        gutter: 1,
    };
    let mut snap_seam = build_empty_snapshot(cam_seam, width, height, &config);
    snap_seam.overlays.push(DrawOverlayLayer {
        layer_id: 99,
        opacity: 1.0,
        content: DrawOverlayContent::Direct {
            track: DrawOverlayTrack::Relief {
                scale: 1.0,
                offset: 0.0,
                mode: ReliefMode::Hillshade,
                blend_mode: ReliefBlendMode::Normal,
                sun_azimuth_deg: 315.0,
                sun_altitude_deg: 45.0,
                z_factor: 1.0,
                slope_max_deg: 45.0,
                colormap: ColormapId::Inferno,
                invert_colormap: false,
            },
            warp: WarpPatchSet {
                frame: Arc::clone(&frame_2t),
                image_width: 1024,
                image_height: 512,
                segments: MIN_WARP_SEGMENTS,
                patches: vec![
                    DrawOverlayPatch {
                        mesh_key: OverlayMeshKey {
                            source: src_seam,
                            relaid: 5,
                            level: 0,
                            x: 0,
                            y: 0,
                            layout: OverlayVertexLayout::Relief,
                        },
                        cell_rect: c0,
                        uv_rect: cell_uv_rect(c0, &k0, layout),
                        carrier_level: 0,
                        texture: t0,
                    },
                    DrawOverlayPatch {
                        mesh_key: OverlayMeshKey {
                            source: src_seam,
                            relaid: 5,
                            level: 0,
                            x: 1,
                            y: 0,
                            layout: OverlayVertexLayout::Relief,
                        },
                        cell_rect: c1,
                        uv_rect: cell_uv_rect(c1, &k1, layout),
                        carrier_level: 0,
                        texture: t1,
                    },
                ],
            },
        },
    });
    let seam_px = render_srgb(
        &mut globe,
        device,
        queue,
        width,
        height,
        &Arc::new(snap_seam),
    );
    let mid_y = height / 2;
    let left_of_seam = pixel_at(&seam_px, width, width / 2 - 2, mid_y);
    let on_seam = pixel_at(&seam_px, width, width / 2, mid_y);
    let right_of_seam = pixel_at(&seam_px, width, width / 2 + 2, mid_y);
    assert!(
        left_of_seam[0].abs_diff(on_seam[0]) <= 2 && on_seam[0].abs_diff(right_of_seam[0]) <= 2,
        "gutter=1 tile seam must be crease-free: left={left_of_seam:?}, seam={on_seam:?}, right={right_of_seam:?}"
    );

    // 5) `carrier_level > 0` scaling invariance: a level-1 carrier (32x32 valid texels covering
    //    the exact same 64x64 image cell with double elevation step per texel) must produce the
    //    same hillshade brightness as level 0 (`exp2(-f32(carrier_level))` cancels the 2x step).
    let src_dem_l1 = SourceId::from_stable_key("relief-ramp-dem-l1");
    let (_, tex_ramp_l1) = upload_r32f_gutter1_tile(
        device,
        queue,
        &mut cache,
        src_dem_l1,
        1,
        1,
        0,
        0,
        32,
        32,
        |x, y| {
            if !(0..32).contains(&x) || !(0..32).contains(&y) {
                f32::NAN
            } else {
                // At level 1 each texel spans 2 level-0 pixels = 200 m -> +200 m per texel.
                500.0 + (x as f32) * 200.0
            }
        },
    );
    let cam_l1 = Camera::at(center_lat, center_lon, 4_000.0);
    let mut snap_l1 = build_empty_snapshot(cam_l1, width, height, &config);
    snap_l1.overlays.push(DrawOverlayLayer {
        layer_id: 43,
        opacity: 1.0,
        content: DrawOverlayContent::Direct {
            track: DrawOverlayTrack::Relief {
                scale: 1.0,
                offset: 0.0,
                mode: ReliefMode::Hillshade,
                blend_mode: ReliefBlendMode::Normal,
                sun_azimuth_deg: 270.0,
                sun_altitude_deg: 45.0,
                z_factor: 1.0,
                slope_max_deg: 45.0,
                colormap: ColormapId::Inferno,
                invert_colormap: false,
            },
            warp: WarpPatchSet {
                frame: Arc::clone(&frame),
                image_width: 64,
                image_height: 64,
                segments: MIN_WARP_SEGMENTS,
                patches: vec![DrawOverlayPatch {
                    mesh_key: OverlayMeshKey {
                        source: src_dem_l1,
                        relaid: 1,
                        level: 0,
                        x: 0,
                        y: 0,
                        layout: OverlayVertexLayout::Relief,
                    },
                    cell_rect: [0.0, 0.0, 64.0, 64.0],
                    uv_rect: [1.0 / 34.0, 1.0 / 34.0, 32.0 / 34.0, 32.0 / 34.0],
                    carrier_level: 1,
                    texture: tex_ramp_l1,
                }],
            },
        },
    });
    let l1_px = render_srgb(&mut globe, device, queue, width, height, &Arc::new(snap_l1));
    let l1_c = pixel_at(&l1_px, width, width / 2, height / 2);
    assert!(
        l1_c[0].abs_diff(lit_c[0]) <= 3,
        "carrier_level=1 hillshade ({l1_c:?}) must match carrier_level=0 ({lit_c:?})"
    );
}
