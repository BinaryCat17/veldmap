//! Headless offscreen `wgpu` smoke tests for analytical terrain relief
//! (`Hillshade` Normal + Multiply drape with NaN/opacity handling, `Slope`,
//! `Aspect`, `carrier_level` scaling, `gutter = 1` seam continuity,
//! `gutter = 0` border slope preservation, 32 B / 56 B mesh-cache
//! non-aliasing, and `DemMosaic` `Rgba8UnormSrgb` scratch compositing).

use std::sync::Arc;

use veldmap_app::gpu_tiles::{GpuTile, GpuTileCache};
use veldmap_app::render::{
    ColormapId, DrawDemMosaicLayer, DrawOverlayContent, DrawOverlayLayer, DrawOverlayPatch,
    DrawOverlayTrack, DrawScaledPatchSet, OverlayMeshKey, OverlayVertexLayout, ReliefBlendMode,
    ReliefMode, ReliefTrackParams, RenderParams, SwipeRenderState, WarpPatchSet,
};
use veldmap_core::geo::{Camera, CrsSpec, Frame};
use veldmap_core::tile::{
    BandKey, CarrierLayout, MIN_WARP_SEGMENTS, QuadtreeConfig, SourceId, cell_image_rect,
    cell_uv_rect,
};

use super::{
    R32fTileSpec, SinglePatchSpec, build_single_patch_layer, upload_overlay_tile,
    upload_r32f_tile_with, utm37_frame,
};
use crate::common::{
    TestGlobe, build_empty_snapshot, pixel_at, render_srgb, shared_headless_device,
};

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
        elev_min_m: 0.0,
        elev_max_m: 4_500.0,
        colormap: if mode == ReliefMode::Elevation {
            ColormapId::Terrain
        } else {
            ColormapId::Inferno
        },
        invert_colormap: false,
    })
}

fn relief_tile_spec(source: SourceId, dims: (u32, u32), gutter: u8) -> R32fTileSpec {
    R32fTileSpec {
        source,
        band: BandKey::Index(0),
        max_level: 0,
        level: 0,
        x: 0,
        y: 0,
        valid_w: dims.0,
        valid_h: dims.1,
        gutter,
        generate_mips: false,
    }
}

#[test]
fn headless_relief_hillshade_multiply_slope_aspect_and_gutter_continuity() {
    let Some((device, queue)) = shared_headless_device() else {
        return;
    };

    let mut globe = TestGlobe::new_srgb(device);
    let mut cache = GpuTileCache::new(32 * 1024 * 1024);
    let frame = utm37_frame(100.0, 64, 64);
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
    let (_, tex_ramp) = upload_r32f_tile_with(
        device,
        queue,
        &mut cache,
        relief_tile_spec(src_dem, (64, 64), 1),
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
        build_single_patch_layer(SinglePatchSpec {
            layer_id: 42,
            opacity,
            frame: &frame,
            img_dims: (64, 64),
            segments: MIN_WARP_SEGMENTS,
            source: src_dem,
            relaid: 1,
            layout: OverlayVertexLayout::Relief,
            uv_rect: uv_ramp,
            carrier_level: 0,
            track,
            texture: Arc::clone(&tex_ramp),
        })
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
        build_single_patch_layer(SinglePatchSpec {
            layer_id: 2,
            opacity: 1.0,
            frame: &frame,
            img_dims: (64, 64),
            segments: MIN_WARP_SEGMENTS,
            source: src_ortho,
            relaid: 2,
            layout: OverlayVertexLayout::Standard,
            uv_rect: [0.0, 0.0, 1.0, 1.0],
            carrier_level: 0,
            track: DrawOverlayTrack::Display,
            texture: Arc::clone(&tex_ortho),
        })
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
    let (_, tex_nan) = upload_r32f_tile_with(
        device,
        queue,
        &mut cache,
        relief_tile_spec(src_nan, (64, 64), 1),
        |_, _| f32::NAN,
    );
    let mul_nan = render_layers(
        &mut globe,
        cam,
        vec![
            ortho_layer(),
            build_single_patch_layer(SinglePatchSpec {
                layer_id: 44,
                opacity: 1.0,
                frame: &frame,
                img_dims: (64, 64),
                segments: MIN_WARP_SEGMENTS,
                source: src_nan,
                relaid: 1,
                layout: OverlayVertexLayout::Relief,
                uv_rect: uv_ramp,
                carrier_level: 0,
                track: relief_track(ReliefMode::Hillshade, ReliefBlendMode::Multiply, 90.0),
                texture: tex_nan,
            }),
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

    // 3b) Hypsometric Elevation (m) mode maps physical elevation through the
    //     Terrain colormap LUT: low west side (~2,000 m) renders lowland
    //     green/blue while high east side (~5,000 m) renders highland snow/rock,
    //     and `invert_colormap` reverses the gradient cleanly.
    let elev_track = |invert_colormap: bool| {
        DrawOverlayTrack::Relief(ReliefTrackParams {
            scale: 1.0,
            offset: 0.0,
            mode: ReliefMode::Elevation,
            blend_mode: ReliefBlendMode::Normal,
            sun_azimuth_deg: 315.0,
            sun_altitude_deg: 45.0,
            z_factor: 1.0,
            slope_max_deg: 45.0,
            elev_min_m: 2_000.0,
            elev_max_m: 5_000.0,
            colormap: ColormapId::Terrain,
            invert_colormap,
        })
    };
    let elev_px = render_layers(&mut globe, cam, vec![ramp_layer(elev_track(false), 1.0)]);
    let elev_low = pixel_at(&elev_px, width, width / 2 - 44, height / 2);
    let elev_high = pixel_at(&elev_px, width, width / 2 + 44, height / 2);
    assert!(
        elev_low[3] == 255
            && elev_high[3] == 255
            && elev_high[0] > elev_low[0] + 60
            && elev_low[1] > elev_low[0],
        "Elevation mode must ramp Terrain LUT from lowland green/blue ({elev_low:?}) to highland rock/snow ({elev_high:?})"
    );
    let elev_inv_px = render_layers(&mut globe, cam, vec![ramp_layer(elev_track(true), 1.0)]);
    let elev_inv_low = pixel_at(&elev_inv_px, width, width / 2 - 44, height / 2);
    let elev_inv_high = pixel_at(&elev_inv_px, width, width / 2 + 44, height / 2);
    assert!(
        elev_inv_low[0] > elev_inv_high[0] + 60,
        "Inverted Elevation LUT must reverse low ({elev_inv_low:?}) and high ({elev_inv_high:?}) tones"
    );

    // Render Scientific (32 B Standard layout) on the exact same (src_dem, relaid=1, 0, 0, 0),
    // then Relief (56 B Relief layout) again: both layouts must coexist without aliasing.
    let sci_px = render_layers(
        &mut globe,
        cam,
        vec![build_single_patch_layer(SinglePatchSpec {
            layer_id: 45,
            opacity: 1.0,
            frame: &frame,
            img_dims: (64, 64),
            segments: MIN_WARP_SEGMENTS,
            source: src_dem,
            relaid: 1,
            layout: OverlayVertexLayout::Standard,
            uv_rect: uv_ramp,
            carrier_level: 0,
            track: DrawOverlayTrack::Scientific {
                scale: 1.0,
                offset: 0.0,
                stretch_min: 500.0,
                stretch_max: 6800.0,
                log10_db: false,
                colormap: ColormapId::Viridis,
                invert_colormap: false,
                nodata_u16: None,
            },
            texture: Arc::clone(&tex_ramp),
        })],
    );
    let sci_c = pixel_at(&sci_px, width, width / 2, height / 2);
    assert!(
        sci_c[3] == 255 && sci_c[1] > 80,
        "Scientific pass on shared mesh coordinates must render cleanly: {sci_c:?}"
    );

    // 4) Two-tile `gutter = 1` seam continuity + `gutter = 0` fallback border slope accuracy.
    let frame_2t = utm37_frame(50.0, 1024, 512);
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
        let (k0, t0) = upload_r32f_tile_with(
            device,
            queue,
            &mut cache,
            R32fTileSpec {
                max_level: 1,
                ..relief_tile_spec(src_seam, (512, 512), gutter)
            },
            &ramp,
        );
        let (k1, t1) = upload_r32f_tile_with(
            device,
            queue,
            &mut cache,
            R32fTileSpec {
                max_level: 1,
                x: 1,
                ..relief_tile_spec(src_seam, (512, 512), gutter)
            },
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
    let (_, tex_ramp_l1) = upload_r32f_tile_with(
        device,
        queue,
        &mut cache,
        R32fTileSpec {
            max_level: 1,
            level: 1,
            ..relief_tile_spec(src_dem_l1, (32, 32), 1)
        },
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
        vec![build_single_patch_layer(SinglePatchSpec {
            layer_id: 43,
            opacity: 1.0,
            frame: &frame,
            img_dims: (64, 64),
            segments: MIN_WARP_SEGMENTS,
            source: src_dem_l1,
            relaid: 1,
            layout: OverlayVertexLayout::Relief,
            uv_rect: [1.0 / 34.0, 1.0 / 34.0, 32.0 / 34.0, 32.0 / 34.0],
            carrier_level: 1,
            track: relief_track(ReliefMode::Hillshade, ReliefBlendMode::Normal, 270.0),
            texture: tex_ramp_l1,
        })],
    );
    let l1_c = pixel_at(&l1_px, width, width / 2, height / 2);
    assert!(
        l1_c[0].abs_diff(lit_c[0]) <= 3,
        "carrier_level=1 hillshade ({l1_c:?}) must match carrier_level=0 ({lit_c:?})"
    );
}

#[test]
fn headless_dem_mosaic_border_non_double_multiply_zero_crack_and_scratch_vram() {
    let Some((device, queue)) = shared_headless_device() else {
        return;
    };

    let mut globe = TestGlobe::new_srgb(device);
    let mut cache = GpuTileCache::new(32 * 1024 * 1024);
    let crs4326 = CrsSpec::from_epsg(4326).expect("EPSG:4326");
    let (width, height) = (128u32, 128u32);
    let config = QuadtreeConfig::default();

    // Two adjacent 1°×1° PixelIsPoint geocells straddling COP-DEM's 50°N
    // latitude-band resolution transition:
    // - South geocell [49°N..50°N, 7°E..8°E]: 65×65 PixelIsPoint (dx = 1/64°, dy = -1/64°)
    //   Top-left corner shifted by -0.5 px => lon_0 = 7.0 - 0.5/64, lat_0 = 50.0 + 0.5/64.
    // - North geocell [50°N..51°N, 7°E..8°E]: 33×65 PixelIsPoint (dx = 1/32°, dy = -1/64°)
    //   Top-left corner shifted by -0.5 px => lon_0 = 7.0 - 0.5/32, lat_0 = 51.0 + 0.5/64.
    // Both geocells overlap by ±0.5 px along lat = 50.0°N and share an identical
    // analytical planar elevation surface z(lat, lon) = 1000 + 30000*(lon - 7) + 30000*(lat - 49).
    let south_w = 65u32;
    let south_h = 65u32;
    let dx_s = 1.0 / 64.0;
    let dy_s = 1.0 / 64.0;
    let frame_south = Arc::new(
        Frame::from_crs_pixel_affine(
            &crs4326,
            [dx_s, 0.0, 7.0 - 0.5 * dx_s, 0.0, -dy_s, 50.0 + 0.5 * dy_s],
            south_w,
            south_h,
        )
        .expect("south geocell frame"),
    );

    let north_w = 33u32;
    let north_h = 65u32;
    let dx_n = 1.0 / 32.0;
    let dy_n = 1.0 / 64.0;
    let frame_north = Arc::new(
        Frame::from_crs_pixel_affine(
            &crs4326,
            [dx_n, 0.0, 7.0 - 0.5 * dx_n, 0.0, -dy_n, 51.0 + 0.5 * dy_n],
            north_w,
            north_h,
        )
        .expect("north geocell frame"),
    );

    let elev_at = |lat: f64, lon: f64| -> f32 {
        (1000.0 + 30_000.0 * (lon - 7.0) + 30_000.0 * (lat - 49.0)) as f32
    };

    let src_s = SourceId::from_stable_key("dem-mosaic-n49-e007");
    let (_, tex_s) = upload_r32f_tile_with(
        device,
        queue,
        &mut cache,
        relief_tile_spec(src_s, (south_w, south_h), 1),
        |x, y| {
            if !(0..south_w as i32).contains(&x) || !(0..south_h as i32).contains(&y) {
                f32::NAN
            } else {
                let lon = 7.0 + f64::from(x) * dx_s;
                let lat = 50.0 - f64::from(y) * dy_s;
                elev_at(lat, lon)
            }
        },
    );

    let src_n = SourceId::from_stable_key("dem-mosaic-n50-e007");
    let (_, tex_n) = upload_r32f_tile_with(
        device,
        queue,
        &mut cache,
        relief_tile_spec(src_n, (north_w, north_h), 1),
        |x, y| {
            if !(0..north_w as i32).contains(&x) || !(0..north_h as i32).contains(&y) {
                f32::NAN
            } else {
                let lon = 7.0 + f64::from(x) * dx_n;
                let lat = 51.0 - f64::from(y) * dy_n;
                elev_at(lat, lon)
            }
        },
    );

    // Uniform bright warm orthophoto covering [49..51, 7..8].
    let frame_bg = Arc::new(
        Frame::from_crs_pixel_affine(
            &crs4326,
            [1.0 / 64.0, 0.0, 7.0, 0.0, -2.0 / 64.0, 51.0],
            64,
            64,
        )
        .expect("bg ortho frame"),
    );
    let src_bg = SourceId::from_stable_key("dem-mosaic-bg-ortho");
    let (_, tex_bg) = upload_overlay_tile(device, queue, &mut cache, src_bg, 8, 8, |_, _| {
        [220, 140, 80, 255]
    });
    let bg_layer = build_single_patch_layer(SinglePatchSpec {
        layer_id: 1,
        opacity: 1.0,
        frame: &frame_bg,
        img_dims: (64, 64),
        segments: MIN_WARP_SEGMENTS,
        source: src_bg,
        relaid: 1,
        layout: OverlayVertexLayout::Standard,
        uv_rect: [0.0, 0.0, 1.0, 1.0],
        carrier_level: 0,
        track: DrawOverlayTrack::Display,
        texture: tex_bg,
    });

    let make_geocell = |frame: &Arc<Frame>,
                        w: u32,
                        h: u32,
                        src: SourceId,
                        tex: &Arc<GpuTile>|
     -> DrawScaledPatchSet {
        let tw = (w + 2) as f32;
        let th = (h + 2) as f32;
        DrawScaledPatchSet {
            warp: WarpPatchSet {
                frame: Arc::clone(frame),
                image_width: w,
                image_height: h,
                segments: MIN_WARP_SEGMENTS,
                patches: vec![DrawOverlayPatch {
                    mesh_key: OverlayMeshKey {
                        source: src,
                        relaid: 1,
                        level: 0,
                        x: 0,
                        y: 0,
                        layout: OverlayVertexLayout::Relief,
                    },
                    cell_rect: [0.0, 0.0, f64::from(w), f64::from(h)],
                    uv_rect: [1.0 / tw, 1.0 / th, (w as f32) / tw, (h as f32) / th],
                    carrier_level: 0,
                    texture: Arc::clone(tex),
                }],
            },
            scale: 1.0,
            offset: 0.0,
            nodata_u16: None,
        }
    };

    // Camera centered directly on the 50.0°N latitude-band seam (7.5°E, 50.0°N).
    let cam = Camera::at(50.0, 7.5, 40_000.0);
    let make_mosaic =
        |mode: ReliefMode, blend: ReliefBlendMode, azimuth: f32, opacity: f32| DrawOverlayLayer {
            layer_id: 77,
            opacity,
            content: DrawOverlayContent::DemMosaic(Box::new(DrawDemMosaicLayer {
                relief: ReliefTrackParams {
                    scale: 1.0,
                    offset: 0.0,
                    mode,
                    blend_mode: blend,
                    sun_azimuth_deg: azimuth,
                    sun_altitude_deg: 45.0,
                    z_factor: 1.0,
                    slope_max_deg: 45.0,
                    elev_min_m: 0.0,
                    elev_max_m: 4_500.0,
                    colormap: if mode == ReliefMode::Elevation {
                        ColormapId::Terrain
                    } else {
                        ColormapId::Inferno
                    },
                    invert_colormap: false,
                },
                geocells: vec![
                    make_geocell(&frame_south, south_w, south_h, src_s, &tex_s),
                    make_geocell(&frame_north, north_w, north_h, src_n, &tex_n),
                ],
            })),
        };

    // 1) Hillshade Multiply over bright orthophoto across the 50°N overlap seam:
    //    Sun from NE (45 deg) puts the SW-facing ramp into deep shadow.
    //    If double-multiply happened in the ±0.5 px overlap band, seam pixels would
    //    darken noticeably below both north and south interiors; if a crack happened,
    //    seam pixels would jump up to bright unshaded ortho (220).
    let mut snap_mul = build_empty_snapshot(cam, width, height, &config);
    snap_mul.overlays = vec![
        bg_layer.clone(),
        make_mosaic(ReliefMode::Hillshade, ReliefBlendMode::Multiply, 45.0, 1.0),
    ];
    let mul_px = render_srgb(
        &mut globe,
        device,
        queue,
        width,
        height,
        &Arc::new(snap_mul),
    );
    assert_eq!(
        globe.renderer.scratch_vram_bytes(),
        (width * height * 4) as usize,
        "DemMosaic must allocate strictly 1 Rgba8UnormSrgb scratch slot (+4 B/px)"
    );
    let mid_x = width / 2;
    let north_in = pixel_at(&mul_px, width, mid_x, height / 2 - 12);
    let south_in = pixel_at(&mul_px, width, mid_x, height / 2 + 12);
    assert!(
        north_in[0] < 185 && south_in[0] < 185,
        "shadowed Multiply must darken orthophoto: north={north_in:?}, south={south_in:?}"
    );
    let min_in = north_in[0].min(south_in[0]);
    let max_in = north_in[0].max(south_in[0]);
    for dy in -4_i32..=4 {
        let py = (height as i32 / 2 + dy) as u32;
        let p = pixel_at(&mul_px, width, mid_x, py);
        assert!(
            p[0] + 4 >= min_in && p[0] <= max_in + 4,
            "50°N PixelIsPoint seam row {py} ({p:?}) must show zero double-multiply darkening and zero bright crack vs interior [{min_in}..={max_in}]"
        );
    }

    // 2) Slope mode alpha-blends cleanly via Rgba0Passthrough.
    let mut snap_slope = build_empty_snapshot(cam, width, height, &config);
    snap_slope.overlays = vec![
        bg_layer.clone(),
        make_mosaic(ReliefMode::Slope, ReliefBlendMode::Normal, 315.0, 1.0),
    ];
    let slope_px = render_srgb(
        &mut globe,
        device,
        queue,
        width,
        height,
        &Arc::new(snap_slope),
    );
    let slope_seam = pixel_at(&slope_px, width, mid_x, height / 2);
    let slope_north = pixel_at(&slope_px, width, mid_x, height / 2 - 12);
    assert!(
        slope_seam[0].abs_diff(slope_north[0]) <= 5 && slope_seam[1].abs_diff(slope_north[1]) <= 5,
        "DemMosaic Slope seam ({slope_seam:?}) must match interior ({slope_north:?})"
    );

    // 3) Hillshade Multiply at partial opacity = 0.5 must match Direct SingleRaster
    //    Hillshade Multiply numerically (verifying premultiplied linear-light
    //    composite + sRGB scratch roundtrip) with zero seam double-darkening.
    let mut snap_half = build_empty_snapshot(cam, width, height, &config);
    snap_half.overlays = vec![
        bg_layer.clone(),
        make_mosaic(ReliefMode::Hillshade, ReliefBlendMode::Multiply, 45.0, 0.5),
    ];
    let half_px = render_srgb(
        &mut globe,
        device,
        queue,
        width,
        height,
        &Arc::new(snap_half),
    );
    let tw_s = (south_w + 2) as f32;
    let th_s = (south_h + 2) as f32;
    let direct_south_half = build_single_patch_layer(SinglePatchSpec {
        layer_id: 78,
        opacity: 0.5,
        frame: &frame_south,
        img_dims: (south_w, south_h),
        segments: MIN_WARP_SEGMENTS,
        source: src_s,
        relaid: 1,
        layout: OverlayVertexLayout::Relief,
        uv_rect: [
            1.0 / tw_s,
            1.0 / th_s,
            (south_w as f32) / tw_s,
            (south_h as f32) / th_s,
        ],
        carrier_level: 0,
        track: relief_track(ReliefMode::Hillshade, ReliefBlendMode::Multiply, 45.0),
        texture: Arc::clone(&tex_s),
    });
    let mut snap_direct_half = build_empty_snapshot(cam, width, height, &config);
    snap_direct_half.overlays = vec![bg_layer.clone(), direct_south_half];
    let direct_half_px = render_srgb(
        &mut globe,
        device,
        queue,
        width,
        height,
        &Arc::new(snap_direct_half),
    );
    let mosaic_half_south = pixel_at(&half_px, width, mid_x, height / 2 + 12);
    let direct_half_south = pixel_at(&direct_half_px, width, mid_x, height / 2 + 12);
    let mosaic_half_seam = pixel_at(&half_px, width, mid_x, height / 2);
    assert!(
        mosaic_half_south[0] > south_in[0] + 10 && mosaic_half_south[0] < 215,
        "opacity=0.5 Multiply ({mosaic_half_south:?}) must sit strictly between opacity=1.0 ({south_in:?}) and unshaded ortho (220)"
    );
    assert!(
        mosaic_half_south[0].abs_diff(direct_half_south[0]) <= 2
            && mosaic_half_south[1].abs_diff(direct_half_south[1]) <= 2
            && mosaic_half_south[2].abs_diff(direct_half_south[2]) <= 2,
        "DemMosaic opacity=0.5 Multiply ({mosaic_half_south:?}) must match Direct SingleRaster ({direct_half_south:?})"
    );
    assert!(
        mosaic_half_seam[0].abs_diff(mosaic_half_south[0]) <= 4,
        "opacity=0.5 50°N seam ({mosaic_half_seam:?}) must not double-darken vs interior ({mosaic_half_south:?})"
    );

    // 4) Uncovered / NaN scratch pixels inside the composite scissor rect under
    //    Rgba0Multiply must discard cleanly and leave the underlying orthophoto
    //    untouched (never darkening transparent scratch to black).
    let src_nan = SourceId::from_stable_key("dem-mosaic-n50-e007-nan");
    let (_, tex_nan) = upload_r32f_tile_with(
        device,
        queue,
        &mut cache,
        relief_tile_spec(src_nan, (north_w, north_h), 1),
        |_, _| f32::NAN,
    );
    let mut snap_nan_hole = build_empty_snapshot(cam, width, height, &config);
    snap_nan_hole.overlays = vec![
        bg_layer.clone(),
        DrawOverlayLayer {
            layer_id: 79,
            opacity: 1.0,
            content: DrawOverlayContent::DemMosaic(Box::new(DrawDemMosaicLayer {
                relief: ReliefTrackParams {
                    scale: 1.0,
                    offset: 0.0,
                    mode: ReliefMode::Hillshade,
                    blend_mode: ReliefBlendMode::Multiply,
                    sun_azimuth_deg: 45.0,
                    sun_altitude_deg: 45.0,
                    z_factor: 1.0,
                    slope_max_deg: 45.0,
                    elev_min_m: 0.0,
                    elev_max_m: 4_500.0,
                    colormap: ColormapId::Inferno,
                    invert_colormap: false,
                },
                geocells: vec![
                    make_geocell(&frame_south, south_w, south_h, src_s, &tex_s),
                    make_geocell(&frame_north, north_w, north_h, src_nan, &tex_nan),
                ],
            })),
        },
    ];
    let nan_hole_px = render_srgb(
        &mut globe,
        device,
        queue,
        width,
        height,
        &Arc::new(snap_nan_hole),
    );
    let north_hole = pixel_at(&nan_hole_px, width, mid_x, height / 2 - 16);
    let south_valid = pixel_at(&nan_hole_px, width, mid_x, height / 2 + 16);
    assert!(
        north_hole[0].abs_diff(220) <= 2
            && north_hole[1].abs_diff(140) <= 2
            && north_hole[2].abs_diff(80) <= 2,
        "NaN/uncovered pixels inside DemMosaic Multiply scissor must preserve orthophoto [220,140,80], got {north_hole:?}"
    );
    assert!(
        south_valid[0] < 185,
        "valid south geocell must remain shaded alongside NaN north geocell, got {south_valid:?}"
    );

    // 5) Swipe curtain clips DemMosaic cleanly before scratch passes (left half untouched ortho).
    let mut snap_swipe = build_empty_snapshot(cam, width, height, &config);
    snap_swipe.overlays = vec![
        bg_layer.clone(),
        make_mosaic(ReliefMode::Hillshade, ReliefBlendMode::Multiply, 45.0, 1.0),
    ];
    let swipe = SwipeRenderState::between_layers(0.5, None, Some(77));
    let snap_swipe_arc = Arc::new(snap_swipe);
    let swipe_px = crate::common::render_with(
        &mut globe,
        device,
        queue,
        wgpu::TextureFormat::Rgba8UnormSrgb,
        RenderParams {
            width,
            height,
            snapshot: &snap_swipe_arc,
            swipe: Some(swipe),
        },
        true,
    );
    let left_half = pixel_at(&swipe_px, width, width / 4, height / 2);
    let right_half = pixel_at(&swipe_px, width, (3 * width) / 4, height / 2);
    assert!(
        left_half[0].abs_diff(220) <= 2 && right_half[0] < 185,
        "Swipe must clip DemMosaic off left half ({left_half:?}) and keep right half shaded ({right_half:?})"
    );

    // 4) Removing DemMosaic releases scratch VRAM immediately back to 0.
    let mut snap_clear = build_empty_snapshot(cam, width, height, &config);
    snap_clear.overlays = vec![bg_layer];
    let _ = render_srgb(
        &mut globe,
        device,
        queue,
        width,
        height,
        &Arc::new(snap_clear),
    );
    assert_eq!(globe.renderer.scratch_vram_bytes(), 0);
}
