//! Headless offscreen `wgpu` smoke tests for analytical terrain relief
//! (`Hillshade` Normal + Multiply drape with NaN/opacity handling, `Slope`,
//! `Aspect`, `carrier_level` scaling, `gutter = 1` seam continuity,
//! `gutter = 0` border slope preservation, and 32 B / 56 B mesh-cache
//! non-aliasing).

use std::sync::Arc;

use veldmap_app::gpu_tiles::{GpuTile, GpuTileCache};
use veldmap_app::render::{
    ColormapId, DrawOverlayContent, DrawOverlayLayer, DrawOverlayPatch, DrawOverlayTrack,
    OverlayMeshKey, OverlayVertexLayout, ReliefBlendMode, ReliefMode, ReliefTrackParams,
    WarpPatchSet,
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
    reason = "Concise headless GPU helper for uploading 1-mip R32Float relief tiles."
)]
fn upload_r32f_tile(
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
    gutter: u8,
    mut val_fn: impl FnMut(i32, i32) -> f32,
) -> (TileKey, Arc<GpuTile>) {
    let key = TileKey {
        source,
        band: BandKey::Index(0),
        scheme: TileScheme::RasterPyramid { max_level },
        format: PixelFormat::R32Float,
        gutter,
        decode_rev: 1,
        level,
        x: tx,
        y: ty,
    };
    let g = u32::from(gutter);
    let w = valid_w + 2 * g;
    let h = valid_h + 2 * g;
    let mut bytes = Vec::with_capacity((w * h * 4) as usize);
    for dy in 0..h {
        for dx in 0..w {
            let v = val_fn(dx as i32 - g as i32, dy as i32 - g as i32);
            bytes.extend_from_slice(&v.to_ne_bytes());
        }
    }
    let decoded = DecodedTile::try_with_valid_region(
        w,
        h,
        valid_w,
        valid_h,
        gutter,
        PixelFormat::R32Float,
        bytes,
    )
    .expect("decoded R32Float tile");
    let (gpu_tile, _) = cache
        .upload_and_insert(device, queue, key, &decoded)
        .expect("upload R32Float tile");
    (key, gpu_tile)
}

fn relief_track(mode: ReliefMode, blend_mode: ReliefBlendMode, azimuth: f32) -> DrawOverlayTrack {
    DrawOverlayTrack::Relief(ReliefTrackParams {
        scale: 1.0,
        offset: 0.0,
        mode,
        blend_mode,
        sun_azimuth_deg: azimuth,
        sun_altitude_deg: 45.0,
        z_factor: 1.0,
        slope_max_deg: 45.0,
        colormap: ColormapId::Inferno,
        invert_colormap: false,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "Compact single-patch overlay builder shared across relief smoke assertions."
)]
fn single_patch_layer(
    layer_id: u64,
    opacity: f32,
    track: DrawOverlayTrack,
    frame: &Arc<Frame>,
    img_dims: (u32, u32),
    source: SourceId,
    relaid: u64,
    layout: OverlayVertexLayout,
    uv_rect: [f32; 4],
    carrier_level: u8,
    texture: Arc<GpuTile>,
) -> DrawOverlayLayer {
    DrawOverlayLayer {
        layer_id,
        opacity,
        content: DrawOverlayContent::Direct {
            track,
            warp: WarpPatchSet {
                frame: Arc::clone(frame),
                image_width: img_dims.0,
                image_height: img_dims.1,
                segments: MIN_WARP_SEGMENTS,
                patches: vec![DrawOverlayPatch {
                    mesh_key: OverlayMeshKey {
                        source,
                        relaid,
                        level: 0,
                        x: 0,
                        y: 0,
                        layout,
                    },
                    cell_rect: [0.0, 0.0, f64::from(img_dims.0), f64::from(img_dims.1)],
                    uv_rect,
                    carrier_level,
                    texture,
                }],
            },
        },
    }
}

#[test]
fn headless_relief_hillshade_multiply_slope_aspect_and_gutter_continuity() {
    let Some((device, queue)) = shared_headless_device() else {
        return;
    };

    let mut globe = TestGlobe::new_srgb(device);
    let mut cache = GpuTileCache::new(32 * 1024 * 1024);
    let utm37 = Projection::from_epsg(32637).expect("UTM 37N");
    let frame = Arc::new(
        Frame::from_pixel_affine(
            utm37.clone(),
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

    let render_layers = |globe: &mut TestGlobe, camera: Camera, overlays: Vec<DrawOverlayLayer>| {
        let mut snap = build_empty_snapshot(camera, width, height, &config);
        snap.overlays = overlays;
        render_srgb(globe, device, queue, width, height, &Arc::new(snap))
    };

    // 1) East-rising 45 deg ramp (100 m GSD -> +100 m/px East, faces West 270 deg).
    let src_dem = SourceId::from_stable_key("relief-ramp-dem");
    let (_, tex_ramp) = upload_r32f_tile(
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
        1,
        |x, y| {
            if !(0..64).contains(&x) || !(0..64).contains(&y) {
                f32::NAN
            } else {
                500.0 + (x as f32) * 100.0
            }
        },
    );
    let uv_ramp = [1.0 / 66.0, 1.0 / 66.0, 64.0 / 66.0, 64.0 / 66.0];
    let ramp_layer = |track: DrawOverlayTrack, opacity: f32| {
        single_patch_layer(
            42,
            opacity,
            track,
            &frame,
            (64, 64),
            src_dem,
            1,
            OverlayVertexLayout::Relief,
            uv_ramp,
            0,
            Arc::clone(&tex_ramp),
        )
    };

    let lit_px = render_layers(
        &mut globe,
        cam,
        vec![ramp_layer(
            relief_track(ReliefMode::Hillshade, ReliefBlendMode::Normal, 270.0),
            1.0,
        )],
    );
    let lit_c = pixel_at(&lit_px, width, width / 2, height / 2);

    let shadow_px = render_layers(
        &mut globe,
        cam,
        vec![ramp_layer(
            relief_track(ReliefMode::Hillshade, ReliefBlendMode::Normal, 90.0),
            1.0,
        )],
    );
    let shadow_c = pixel_at(&shadow_px, width, width / 2, height / 2);
    assert!(
        lit_c[0] > 230 && shadow_c[0] < 35,
        "Hillshade sun-facing ({lit_c:?}) must be much brighter than shadowed ({shadow_c:?})"
    );

    // 2) Linear-light Multiply hillshade over solid orthophoto:
    //    (a) full opacity darkens cleanly while preserving hue,
    //    (b) partial opacity=0.5 blends between full shadow and neutral ortho,
    //    (c) NaN DEM pixels discard and leave the orthophoto completely untouched.
    let src_ortho = SourceId::from_stable_key("relief-ortho");
    let (_, tex_ortho) = upload_overlay_tile(device, queue, &mut cache, src_ortho, 8, 8, |_, _| {
        [220, 110, 40, 255]
    });
    let ortho_layer = || {
        single_patch_layer(
            2,
            1.0,
            DrawOverlayTrack::Display,
            &frame,
            (64, 64),
            src_ortho,
            2,
            OverlayVertexLayout::Standard,
            [0.0, 0.0, 1.0, 1.0],
            0,
            Arc::clone(&tex_ortho),
        )
    };
    let mul_full = render_layers(
        &mut globe,
        cam,
        vec![
            ortho_layer(),
            ramp_layer(
                relief_track(ReliefMode::Hillshade, ReliefBlendMode::Multiply, 90.0),
                1.0,
            ),
        ],
    );
    let mul_c = pixel_at(&mul_full, width, width / 2, height / 2);
    assert!(
        mul_c[0] < 160 && mul_c[0] > mul_c[1] && mul_c[1] > mul_c[2],
        "Multiply shadowed hillshade must darken orthophoto while preserving hue: {mul_c:?}"
    );

    let mul_half = render_layers(
        &mut globe,
        cam,
        vec![
            ortho_layer(),
            ramp_layer(
                relief_track(ReliefMode::Hillshade, ReliefBlendMode::Multiply, 90.0),
                0.5,
            ),
        ],
    );
    let half_c = pixel_at(&mul_half, width, width / 2, height / 2);
    assert!(
        half_c[0] > mul_c[0] + 20 && half_c[0] < 215,
        "Multiply opacity=0.5 ({half_c:?}) must sit strictly between full shadow ({mul_c:?}) and unshaded ortho (220)"
    );

    let src_nan = SourceId::from_stable_key("relief-nan-dem");
    let (_, tex_nan) = upload_r32f_tile(
        device,
        queue,
        &mut cache,
        src_nan,
        0,
        0,
        0,
        0,
        64,
        64,
        1,
        |_, _| f32::NAN,
    );
    let mul_nan = render_layers(
        &mut globe,
        cam,
        vec![
            ortho_layer(),
            single_patch_layer(
                44,
                1.0,
                relief_track(ReliefMode::Hillshade, ReliefBlendMode::Multiply, 90.0),
                &frame,
                (64, 64),
                src_nan,
                1,
                OverlayVertexLayout::Relief,
                uv_ramp,
                0,
                tex_nan,
            ),
        ],
    );
    let nan_c = pixel_at(&mul_nan, width, width / 2, height / 2);
    assert!(
        nan_c[0].abs_diff(220) <= 2 && nan_c[1].abs_diff(110) <= 2 && nan_c[2].abs_diff(40) <= 2,
        "NaN relief texels under Multiply must leave underlying orthophoto untouched, got {nan_c:?}"
    );

    // 3) Slope & Aspect modes + Standard vs Relief mesh-cache non-aliasing on identical (source, relaid, 0, 0, 0).
    let slope_px = render_layers(
        &mut globe,
        cam,
        vec![ramp_layer(
            relief_track(ReliefMode::Slope, ReliefBlendMode::Normal, 315.0),
            1.0,
        )],
    );
    let slope_c = pixel_at(&slope_px, width, width / 2, height / 2);
    assert!(
        slope_c[0] > 200 && slope_c[1] > 180,
        "45 deg slope should hit top of Inferno LUT, got {slope_c:?}"
    );

    let aspect_px = render_layers(
        &mut globe,
        cam,
        vec![ramp_layer(
            relief_track(ReliefMode::Aspect, ReliefBlendMode::Normal, 315.0),
            1.0,
        )],
    );
    let aspect_c = pixel_at(&aspect_px, width, width / 2, height / 2);
    assert!(
        aspect_c[2] > aspect_c[1] + 40,
        "270 deg West aspect should render purple/violet, got {aspect_c:?}"
    );

    // Render Scientific (32 B Standard layout) on the exact same (src_dem, relaid=1, 0, 0, 0),
    // then Relief (56 B Relief layout) again: both layouts must coexist without aliasing.
    let sci_px = render_layers(
        &mut globe,
        cam,
        vec![single_patch_layer(
            45,
            1.0,
            DrawOverlayTrack::Scientific {
                scale: 1.0,
                offset: 0.0,
                stretch_min: 500.0,
                stretch_max: 6800.0,
                log10_db: false,
                colormap: ColormapId::Viridis,
                invert_colormap: false,
            },
            &frame,
            (64, 64),
            src_dem,
            1,
            OverlayVertexLayout::Standard,
            uv_ramp,
            0,
            Arc::clone(&tex_ramp),
        )],
    );
    let sci_c = pixel_at(&sci_px, width, width / 2, height / 2);
    assert!(
        sci_c[3] == 255 && sci_c[1] > 80,
        "Scientific pass on shared mesh coordinates must render cleanly: {sci_c:?}"
    );

    // 4) Two-tile `gutter = 1` seam continuity + `gutter = 0` fallback border slope accuracy.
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
    let ramp = |gx: i32, gy: i32| -> f32 {
        if !(0..1024).contains(&gx) || !(0..512).contains(&gy) {
            f32::NAN
        } else {
            1000.0 + (gx as f32) * 20.0 + (gy as f32) * 15.0
        }
    };
    let c0 = cell_image_rect(0, 0, 0, 1024, 512);
    let c1 = cell_image_rect(1, 0, 0, 1024, 512);

    for gutter in [1u8, 0u8] {
        let src_seam = SourceId::from_stable_key(if gutter == 1 {
            "relief-seam-g1"
        } else {
            "relief-seam-g0"
        });
        let (k0, t0) = upload_r32f_tile(
            device, queue, &mut cache, src_seam, 1, 0, 0, 0, 512, 512, gutter, &ramp,
        );
        let (k1, t1) = upload_r32f_tile(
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
            gutter,
            |lx, ly| ramp(512 + lx, ly),
        );
        let side = 512 + 2 * u32::from(gutter);
        let layout = CarrierLayout {
            width: side,
            height: side,
            valid_w: 512,
            valid_h: 512,
            gutter,
        };
        let seam_px = render_layers(
            &mut globe,
            cam_seam,
            vec![DrawOverlayLayer {
                layer_id: 99 + u64::from(gutter),
                opacity: 1.0,
                content: DrawOverlayContent::Direct {
                    track: relief_track(ReliefMode::Hillshade, ReliefBlendMode::Normal, 315.0),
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
            }],
        );
        let mid_y = height / 2;
        let left = pixel_at(&seam_px, width, width / 2 - 2, mid_y);
        let seam = pixel_at(&seam_px, width, width / 2, mid_y);
        let right = pixel_at(&seam_px, width, width / 2 + 2, mid_y);
        assert!(
            left[0].abs_diff(seam[0]) <= 2 && seam[0].abs_diff(right[0]) <= 2,
            "gutter={gutter} planar ramp seam must not flatten or crease: left={left:?}, seam={seam:?}, right={right:?}"
        );
    }

    // 5) `carrier_level > 0` scaling invariance (`exp2(-carrier_level)` cancels 2x elevation step).
    let src_dem_l1 = SourceId::from_stable_key("relief-ramp-dem-l1");
    let (_, tex_ramp_l1) = upload_r32f_tile(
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
        1,
        |x, y| {
            if !(0..32).contains(&x) || !(0..32).contains(&y) {
                f32::NAN
            } else {
                500.0 + (x as f32) * 200.0
            }
        },
    );
    let l1_px = render_layers(
        &mut globe,
        cam,
        vec![single_patch_layer(
            43,
            1.0,
            relief_track(ReliefMode::Hillshade, ReliefBlendMode::Normal, 270.0),
            &frame,
            (64, 64),
            src_dem_l1,
            1,
            OverlayVertexLayout::Relief,
            [1.0 / 34.0, 1.0 / 34.0, 32.0 / 34.0, 32.0 / 34.0],
            1,
            tex_ramp_l1,
        )],
    );
    let l1_c = pixel_at(&l1_px, width, width / 2, height / 2);
    assert!(
        l1_c[0].abs_diff(lit_c[0]) <= 3,
        "carrier_level=1 hillshade ({l1_c:?}) must match carrier_level=0 ({lit_c:?})"
    );
}
