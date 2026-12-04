//! Headless GPU smoke tests for post-body depth-less raster overlays:
//! direct warp meshes (display, scientific, categorical), screen-space
//! Band Math / MRT / SCL masking, split-screen swipe scissor clipping,
//! and dual-epoch temporal diff / cross-fade compositing.

mod band_math;
mod direct;
mod relief;
mod swipe;
mod temporal;

use std::sync::Arc;

use veldmap_app::gpu_tiles::{GpuTile, GpuTileCache};
use veldmap_app::render::{
    DrawOverlayContent, DrawOverlayLayer, DrawOverlayPatch, DrawOverlayTrack, DrawScratchBand,
    OverlayMeshKey, OverlayVertexLayout, WarpPatchSet,
};
use veldmap_core::geo::{Frame, Projection};
use veldmap_core::tile::{
    BandKey, DecodedTile, MIN_WARP_SEGMENTS, PixelFormat, SCIENTIFIC_U16_REV_BIT, SourceId,
    TileKey, TileScheme,
};
use veldmap_raster::{generate_r16u_scientific_mipmaps, generate_tile_mipmaps};

pub(super) struct SinglePatchSpec<'a> {
    pub(super) layer_id: u64,
    pub(super) opacity: f32,
    pub(super) frame: &'a Arc<Frame>,
    pub(super) img_dims: (u32, u32),
    pub(super) segments: u32,
    pub(super) source: SourceId,
    pub(super) relaid: u64,
    pub(super) layout: OverlayVertexLayout,
    pub(super) uv_rect: [f32; 4],
    pub(super) carrier_level: u8,
    pub(super) track: DrawOverlayTrack,
    pub(super) texture: Arc<GpuTile>,
}

pub(super) fn build_single_patch_layer(spec: SinglePatchSpec<'_>) -> DrawOverlayLayer {
    DrawOverlayLayer {
        layer_id: spec.layer_id,
        opacity: spec.opacity,
        content: DrawOverlayContent::Direct {
            track: spec.track,
            warp: WarpPatchSet {
                frame: Arc::clone(spec.frame),
                image_width: spec.img_dims.0,
                image_height: spec.img_dims.1,
                segments: spec.segments,
                patches: vec![DrawOverlayPatch {
                    mesh_key: OverlayMeshKey {
                        source: spec.source,
                        relaid: spec.relaid,
                        level: 0,
                        x: 0,
                        y: 0,
                        layout: spec.layout,
                    },
                    cell_rect: [
                        0.0,
                        0.0,
                        f64::from(spec.img_dims.0),
                        f64::from(spec.img_dims.1),
                    ],
                    uv_rect: spec.uv_rect,
                    carrier_level: spec.carrier_level,
                    texture: spec.texture,
                }],
            },
        },
    }
}

pub(super) fn single_patch_layer(
    frame: &Arc<Frame>,
    source: SourceId,
    relaid: u64,
    segments: u32,
    track: DrawOverlayTrack,
    texture: Arc<GpuTile>,
) -> DrawOverlayLayer {
    build_single_patch_layer(SinglePatchSpec {
        layer_id: relaid,
        opacity: 1.0,
        frame,
        img_dims: (512, 512),
        segments,
        source,
        relaid,
        layout: OverlayVertexLayout::Standard,
        uv_rect: [0.0, 0.0, 1.0, 1.0],
        carrier_level: 0,
        track,
        texture,
    })
}

pub(super) fn utm37_frame(gsd_m: f64, width: u32, height: u32) -> Arc<Frame> {
    let utm37 = Projection::from_epsg(32637).expect("UTM 37N");
    Arc::new(
        Frame::from_pixel_affine(
            utm37,
            [gsd_m, 0.0, 500_000.0, 0.0, -gsd_m, 5_250_000.0],
            width,
            height,
        )
        .expect("utm37"),
    )
}

pub(super) fn utm37_test_frame() -> Arc<Frame> {
    utm37_frame(100.0, 512, 512)
}

pub(super) fn upload_overlay_tile(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    cache: &mut GpuTileCache,
    source: SourceId,
    w: u32,
    h: u32,
    mut pixel_fn: impl FnMut(u32, u32) -> [u8; 4],
) -> (TileKey, Arc<GpuTile>) {
    let key = TileKey {
        source,
        band: BandKey::Display,
        scheme: TileScheme::RasterPyramid { max_level: 0 },
        format: PixelFormat::Rgba8UnormSrgb,
        gutter: 0,
        decode_rev: 1,
        level: 0,
        x: 0,
        y: 0,
    };
    let mut data = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            data.extend_from_slice(&pixel_fn(x, y));
        }
    }
    let decoded =
        DecodedTile::try_new(w, h, PixelFormat::Rgba8UnormSrgb, data).expect("decoded tile");
    let (gpu_tile, _) = cache
        .upload_and_insert(device, queue, key, &decoded)
        .expect("uploaded overlay tile");
    (key, gpu_tile)
}

pub(super) struct R32fTileSpec {
    pub(super) source: SourceId,
    pub(super) band: BandKey,
    pub(super) max_level: u8,
    pub(super) level: u8,
    pub(super) x: u32,
    pub(super) y: u32,
    pub(super) valid_w: u32,
    pub(super) valid_h: u32,
    pub(super) gutter: u8,
    pub(super) generate_mips: bool,
}

pub(super) fn upload_r32f_tile_with(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    cache: &mut GpuTileCache,
    spec: R32fTileSpec,
    mut val_fn: impl FnMut(i32, i32) -> f32,
) -> (TileKey, Arc<GpuTile>) {
    let key = TileKey {
        source: spec.source,
        band: spec.band,
        scheme: TileScheme::RasterPyramid {
            max_level: spec.max_level,
        },
        format: PixelFormat::R32Float,
        gutter: spec.gutter,
        decode_rev: 1,
        level: spec.level,
        x: spec.x,
        y: spec.y,
    };
    let g = u32::from(spec.gutter);
    let w = spec.valid_w + 2 * g;
    let h = spec.valid_h + 2 * g;
    let mut bytes = Vec::with_capacity((w * h * 4) as usize);
    for dy in 0..h {
        for dx in 0..w {
            let v = val_fn(dx as i32 - g as i32, dy as i32 - g as i32);
            bytes.extend_from_slice(&v.to_ne_bytes());
        }
    }
    let mut decoded = DecodedTile::try_with_valid_region(
        w,
        h,
        spec.valid_w,
        spec.valid_h,
        spec.gutter,
        PixelFormat::R32Float,
        bytes,
    )
    .expect("r32f");
    if spec.generate_mips {
        generate_tile_mipmaps(&mut decoded);
    }
    let (gpu_tile, _) = cache
        .upload_and_insert(device, queue, key, &decoded)
        .expect("upload r32f");
    (key, gpu_tile)
}

#[expect(
    clippy::too_many_arguments,
    reason = "Concise headless GPU test helper for uploading synthetic R32Float tiles."
)]
pub(super) fn upload_r32f_tile(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    cache: &mut GpuTileCache,
    source: SourceId,
    band: BandKey,
    w: u32,
    h: u32,
    mut val_fn: impl FnMut(u32, u32) -> f32,
) -> (TileKey, Arc<GpuTile>) {
    upload_r32f_tile_with(
        device,
        queue,
        cache,
        R32fTileSpec {
            source,
            band,
            max_level: 0,
            level: 0,
            x: 0,
            y: 0,
            valid_w: w,
            valid_h: h,
            gutter: 0,
            generate_mips: true,
        },
        |x, y| val_fn(x as u32, y as u32),
    )
}

pub(super) fn upload_r8u_tile(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    cache: &mut GpuTileCache,
    source: SourceId,
    w: u32,
    h: u32,
    mut class_fn: impl FnMut(u32, u32) -> u8,
) -> (TileKey, Arc<GpuTile>) {
    let key = TileKey {
        source,
        band: BandKey::Index(0),
        scheme: TileScheme::RasterPyramid { max_level: 0 },
        format: PixelFormat::R8Uint,
        gutter: 0,
        decode_rev: 1,
        level: 0,
        x: 0,
        y: 0,
    };
    let mut bytes = Vec::with_capacity((w * h) as usize);
    for y in 0..h {
        for x in 0..w {
            bytes.push(class_fn(x, y));
        }
    }
    let decoded = DecodedTile::try_new(w, h, PixelFormat::R8Uint, bytes).expect("r8u");
    let (gpu_tile, _) = cache
        .upload_and_insert(device, queue, key, &decoded)
        .expect("upload r8u");
    (key, gpu_tile)
}

pub(super) fn upload_r16u_tile(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    cache: &mut GpuTileCache,
    source: SourceId,
    width: u32,
    height: u32,
    fill: impl Fn(u32, u32) -> u16,
) -> (TileKey, Arc<GpuTile>) {
    let key = TileKey {
        source,
        band: BandKey::Index(0),
        scheme: TileScheme::RasterPyramid { max_level: 0 },
        format: PixelFormat::R16Uint,
        gutter: 0,
        decode_rev: 1,
        level: 0,
        x: 0,
        y: 0,
    };
    let mut bytes = Vec::with_capacity((width * height * 2) as usize);
    for y in 0..height {
        for x in 0..width {
            bytes.extend_from_slice(&fill(x, y).to_le_bytes());
        }
    }
    let decoded = DecodedTile::try_new(width, height, PixelFormat::R16Uint, bytes)
        .expect("valid R16Uint decoded tile");
    let (gpu_tile, _) = cache
        .upload_and_insert(device, queue, key, &decoded)
        .expect("upload r16u");
    (key, gpu_tile)
}

#[expect(
    clippy::too_many_arguments,
    reason = "Concise headless GPU test helper for uploading synthetic scientific R16Uint tiles."
)]
pub(super) fn upload_r16u_scientific_tile(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    cache: &mut GpuTileCache,
    source: SourceId,
    band: BandKey,
    w: u32,
    h: u32,
    nodata_u16: Option<u16>,
    mut val_fn: impl FnMut(u32, u32) -> u16,
) -> (TileKey, Arc<GpuTile>) {
    let key = TileKey {
        source,
        band,
        scheme: TileScheme::RasterPyramid { max_level: 0 },
        format: PixelFormat::R16Uint,
        gutter: 0,
        decode_rev: 2 | SCIENTIFIC_U16_REV_BIT,
        level: 0,
        x: 0,
        y: 0,
    };
    let mut bytes = Vec::with_capacity((w * h * 2) as usize);
    for y in 0..h {
        for x in 0..w {
            bytes.extend_from_slice(&val_fn(x, y).to_ne_bytes());
        }
    }
    let mut decoded =
        DecodedTile::try_new(w, h, PixelFormat::R16Uint, bytes).expect("r16u scientific tile");
    generate_r16u_scientific_mipmaps(&mut decoded, nodata_u16);
    let (gpu_tile, _) = cache
        .upload_and_insert(device, queue, key, &decoded)
        .expect("upload r16u scientific");
    (key, gpu_tile)
}

#[expect(
    clippy::too_many_arguments,
    reason = "Concise headless GPU test helper for building DrawScratchBand fixtures."
)]
pub(super) fn scratch_band_u16(
    frame: &Arc<Frame>,
    source: SourceId,
    relaid: u64,
    img_w: u32,
    img_h: u32,
    scale: f32,
    offset: f32,
    nodata_u16: Option<u16>,
    texture: Arc<GpuTile>,
) -> DrawScratchBand {
    DrawScratchBand::new_with_nodata(
        WarpPatchSet {
            frame: Arc::clone(frame),
            image_width: img_w,
            image_height: img_h,
            segments: MIN_WARP_SEGMENTS,
            patches: vec![DrawOverlayPatch {
                mesh_key: OverlayMeshKey {
                    source,
                    relaid,
                    level: 0,
                    x: 0,
                    y: 0,
                    layout: OverlayVertexLayout::Standard,
                },
                cell_rect: [0.0, 0.0, f64::from(img_w), f64::from(img_h)],
                uv_rect: [0.0, 0.0, 1.0, 1.0],
                carrier_level: 0,
                texture,
            }],
        },
        scale,
        offset,
        nodata_u16,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "Concise headless GPU test helper for building DrawScratchBand fixtures."
)]
pub(super) fn scratch_band(
    frame: &Arc<Frame>,
    source: SourceId,
    relaid: u64,
    img_w: u32,
    img_h: u32,
    scale: f32,
    offset: f32,
    texture: Arc<GpuTile>,
) -> DrawScratchBand {
    DrawScratchBand::new(
        WarpPatchSet {
            frame: Arc::clone(frame),
            image_width: img_w,
            image_height: img_h,
            segments: MIN_WARP_SEGMENTS,
            patches: vec![DrawOverlayPatch {
                mesh_key: OverlayMeshKey {
                    source,
                    relaid,
                    level: 0,
                    x: 0,
                    y: 0,
                    layout: OverlayVertexLayout::Standard,
                },
                cell_rect: [0.0, 0.0, f64::from(img_w), f64::from(img_h)],
                uv_rect: [0.0, 0.0, 1.0, 1.0],
                carrier_level: 0,
                texture,
            }],
        },
        scale,
        offset,
    )
}
