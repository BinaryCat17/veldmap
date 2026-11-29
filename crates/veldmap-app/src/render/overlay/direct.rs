//! Direct-track post-body warp-mesh overlay uniform preparation and Pass-2
//! draw recording (`Display`, `Scientific`, `Categorical`, and analytical
//! `Relief` tracks).

use std::sync::Arc;

use veldmap_core::glam::DVec3;
use veldmap_core::tile::PixelFormat;

use crate::gpu_tiles::GpuTile;
use crate::terrain::{
    ReliefBlendMode, ReliefMode, clamp_slope_max_deg, clamp_sun_altitude_deg,
    clamp_sun_azimuth_deg, clamp_z_factor,
};

use super::super::bind_groups::TileBindGroupCache;
use super::super::palette_cache::PaletteCache;
use super::super::pipelines::OverlayPipelines;
use super::super::snapshot::{
    DrawOverlayPatch, DrawOverlayTrack, OverlayVertexLayout, WarpPatchSet,
};
use super::super::uniforms::{
    CategoricalPatchUniform, DynamicUniformArena, OverlayPatchUniform, ReliefBlendShaderMode,
    ReliefPatchUniform, ReliefShaderMode, ScientificPatchUniform, ScientificStretchMode,
    UniformSlot,
};
use super::mesh::OverlayMeshPool;
use super::{safe_inv_range, sanitize_scale_offset};

type TileTextureLookup =
    for<'a, 'b> fn(&'a TileBindGroupCache, &'b Arc<GpuTile>) -> Option<&'a wgpu::BindGroup>;

fn lookup_rgba8_tile<'a>(
    bind_groups: &'a TileBindGroupCache,
    tile: &Arc<GpuTile>,
) -> Option<&'a wgpu::BindGroup> {
    bind_groups.get(tile, PixelFormat::Rgba8UnormSrgb)
}

fn lookup_r32f_tile<'a>(
    bind_groups: &'a TileBindGroupCache,
    tile: &Arc<GpuTile>,
) -> Option<&'a wgpu::BindGroup> {
    bind_groups.get(tile, PixelFormat::R32Float)
}

fn expected_vertex_layout(track: &DrawOverlayTrack) -> OverlayVertexLayout {
    match track {
        DrawOverlayTrack::Relief(_) => OverlayVertexLayout::Relief,
        DrawOverlayTrack::Display
        | DrawOverlayTrack::Scientific { .. }
        | DrawOverlayTrack::Categorical { .. } => OverlayVertexLayout::Standard,
    }
}

/// Per-layer Pass-2 pipeline, dynamic uniform slot, expected vertex layout,
/// optional palette LUT, and tile-format bind-group lookup resolved once per
/// direct overlay layer.
struct LayerDrawBindings<'a> {
    pipeline: &'a wgpu::RenderPipeline,
    uniform_bg: &'a wgpu::BindGroup,
    expected_layout: OverlayVertexLayout,
    palette_bg: Option<&'a wgpu::BindGroup>,
    texture_lookup: TileTextureLookup,
}

impl<'a> LayerDrawBindings<'a> {
    fn resolve(
        track: &DrawOverlayTrack,
        pipelines: &'a OverlayPipelines,
        arena: &'a DynamicUniformArena,
        palettes: &'a PaletteCache,
    ) -> Option<Self> {
        match track {
            DrawOverlayTrack::Display => Some(Self {
                pipeline: &pipelines.display,
                uniform_bg: arena.bind_group(UniformSlot::Overlay),
                expected_layout: OverlayVertexLayout::Standard,
                palette_bg: None,
                texture_lookup: lookup_rgba8_tile,
            }),
            DrawOverlayTrack::Scientific { .. } => Some(Self {
                pipeline: &pipelines.scientific,
                uniform_bg: arena.bind_group(UniformSlot::Scientific),
                expected_layout: OverlayVertexLayout::Standard,
                palette_bg: Some(palettes.bind_group(track)?),
                texture_lookup: lookup_r32f_tile,
            }),
            DrawOverlayTrack::Categorical { .. } => Some(Self {
                pipeline: &pipelines.categorical,
                uniform_bg: arena.bind_group(UniformSlot::Categorical),
                expected_layout: OverlayVertexLayout::Standard,
                palette_bg: Some(palettes.bind_group(track)?),
                texture_lookup: TileBindGroupCache::get_uint,
            }),
            DrawOverlayTrack::Relief(r) => {
                let pipeline = if r.mode == ReliefMode::Hillshade
                    && r.blend_mode == ReliefBlendMode::Multiply
                {
                    &pipelines.relief_multiply
                } else {
                    &pipelines.relief_alpha
                };
                Some(Self {
                    pipeline,
                    uniform_bg: arena.bind_group(UniformSlot::Relief),
                    expected_layout: OverlayVertexLayout::Relief,
                    palette_bg: Some(
                        palettes
                            .bind_group(track)
                            .unwrap_or_else(|| palettes.dummy_bind_group()),
                    ),
                    texture_lookup: lookup_r32f_tile,
                })
            }
        }
    }

    fn texture_bind_group(
        &self,
        bind_groups: &'a TileBindGroupCache,
        texture: &Arc<GpuTile>,
    ) -> Option<&'a wgpu::BindGroup> {
        (self.texture_lookup)(bind_groups, texture)
    }
}

/// Pre-clamped relief shader parameters shared by direct `Relief` overlays and
/// `DemMosaic` scratch passes (with per-geocell `(scale, offset)` passed at
/// uniform push time).
#[derive(Clone, Copy)]
pub(super) struct PreparedReliefParams {
    pub(super) sun_azimuth_rad: f32,
    pub(super) sun_altitude_rad: f32,
    pub(super) z_factor: f32,
    pub(super) slope_inv_max_deg: f32,
    pub(super) relief_mode: u32,
    pub(super) blend_mode: u32,
    pub(super) invert_colormap: u32,
}

impl PreparedReliefParams {
    pub(super) fn from_track_params(r: &super::super::snapshot::ReliefTrackParams) -> Self {
        let effective_blend = if r.mode == ReliefMode::Hillshade {
            r.blend_mode
        } else {
            ReliefBlendMode::Normal
        };
        Self {
            sun_azimuth_rad: clamp_sun_azimuth_deg(r.sun_azimuth_deg).to_radians(),
            sun_altitude_rad: clamp_sun_altitude_deg(r.sun_altitude_deg).to_radians(),
            z_factor: clamp_z_factor(r.z_factor),
            slope_inv_max_deg: 1.0 / clamp_slope_max_deg(r.slope_max_deg),
            relief_mode: ReliefShaderMode::from_mode(r.mode).as_u32(),
            blend_mode: ReliefBlendShaderMode::from_blend(effective_blend).as_u32(),
            invert_colormap: u32::from(r.invert_colormap),
        }
    }
}

/// Push `ReliefPatchUniform` entries for a list of analytical relief (`56 B`
/// `OverlayVertexLayout::Relief`) warp patches (shared by direct single-file
/// Relief overlays and `DemMosaic` scratch passes).
#[expect(
    clippy::too_many_arguments,
    reason = "internal GPU patch uniform staging helper"
)]
pub(super) fn push_relief_patch_uniforms(
    meshes: &OverlayMeshPool,
    arena: &mut DynamicUniformArena,
    eye: DVec3,
    patches: &[DrawOverlayPatch],
    params: PreparedReliefParams,
    scale: f32,
    offset: f32,
    opacity: f32,
) -> Vec<Option<u32>> {
    let (safe_scale, safe_offset) = sanitize_scale_offset(scale, offset);
    let mut offsets = Vec::with_capacity(patches.len());
    for patch in patches {
        let off = (patch.mesh_key.layout == OverlayVertexLayout::Relief)
            .then(|| meshes.peek(&patch.mesh_key))
            .flatten()
            .map(|mesh| {
                let offset_eye = (mesh.origin_ecef_m - eye).as_vec3().to_array();
                arena.push(&ReliefPatchUniform {
                    offset_eye,
                    opacity,
                    uv_rect: patch.uv_rect,
                    scale: safe_scale,
                    offset: safe_offset,
                    sun_azimuth_rad: params.sun_azimuth_rad,
                    sun_altitude_rad: params.sun_altitude_rad,
                    z_factor: params.z_factor,
                    slope_inv_max_deg: params.slope_inv_max_deg,
                    relief_mode: params.relief_mode,
                    blend_mode: params.blend_mode,
                    carrier_level: u32::from(patch.carrier_level),
                    invert_colormap: params.invert_colormap,
                    _pad0: 0,
                    _pad1: 0,
                })
            });
        offsets.push(off);
    }
    offsets
}

#[derive(Clone, Copy)]
enum PreparedTrackParams {
    Display,
    Scientific {
        scale: f32,
        offset: f32,
        stretch_min: f32,
        stretch_inv_range: f32,
        stretch_mode: u32,
        invert_colormap: u32,
    },
    Categorical {
        has_nodata: u32,
        nodata_value: u32,
    },
    Relief {
        scale: f32,
        offset: f32,
        params: PreparedReliefParams,
    },
}

impl PreparedTrackParams {
    fn from_track(track: &DrawOverlayTrack) -> Self {
        match track {
            DrawOverlayTrack::Display => Self::Display,
            DrawOverlayTrack::Scientific {
                scale,
                offset,
                stretch_min,
                stretch_max,
                log10_db,
                invert_colormap,
                ..
            } => {
                let (safe_scale, safe_offset) = sanitize_scale_offset(*scale, *offset);
                let (stretch_min, stretch_inv_range) = safe_inv_range(*stretch_min, *stretch_max);
                Self::Scientific {
                    scale: safe_scale,
                    offset: safe_offset,
                    stretch_min,
                    stretch_inv_range,
                    stretch_mode: ScientificStretchMode::from_log10_db(*log10_db).as_u32(),
                    invert_colormap: u32::from(*invert_colormap),
                }
            }
            DrawOverlayTrack::Categorical { nodata_value, .. } => Self::Categorical {
                has_nodata: u32::from(nodata_value.is_some()),
                nodata_value: nodata_value.unwrap_or(0),
            },
            DrawOverlayTrack::Relief(r) => Self::Relief {
                scale: r.scale,
                offset: r.offset,
                params: PreparedReliefParams::from_track_params(r),
            },
        }
    }
}

/// Push `OverlayPatchUniform` entries for a list of Display (`Rgba8UnormSrgb`)
/// warp patches (shared by direct Display layers and DirectDisplay temporal
/// cross-fade scratch passes).
pub(super) fn push_display_patch_uniforms(
    meshes: &OverlayMeshPool,
    arena: &mut DynamicUniformArena,
    eye: DVec3,
    patches: &[DrawOverlayPatch],
    opacity: f32,
) -> Vec<Option<u32>> {
    let mut offsets = Vec::with_capacity(patches.len());
    for patch in patches {
        let off = (patch.mesh_key.layout == OverlayVertexLayout::Standard)
            .then(|| meshes.peek(&patch.mesh_key))
            .flatten()
            .map(|mesh| {
                let offset_eye = (mesh.origin_ecef_m - eye).as_vec3().to_array();
                arena.push(&OverlayPatchUniform {
                    offset_eye,
                    opacity,
                    uv_rect: patch.uv_rect,
                })
            });
        offsets.push(off);
    }
    offsets
}

/// Push dynamic uniforms for one direct-track (`Display` / `Scientific` /
/// `Categorical` / `Relief`) overlay layer.
pub(super) fn push_direct_uniforms(
    meshes: &OverlayMeshPool,
    arena: &mut DynamicUniformArena,
    eye: DVec3,
    track: &DrawOverlayTrack,
    warp: &WarpPatchSet,
    opacity: f32,
) -> Vec<Option<u32>> {
    if opacity <= 0.001 {
        return Vec::new();
    }
    let expected_layout = expected_vertex_layout(track);
    let params = PreparedTrackParams::from_track(track);
    if matches!(params, PreparedTrackParams::Display) {
        return push_display_patch_uniforms(meshes, arena, eye, &warp.patches, opacity);
    }
    if let PreparedTrackParams::Relief {
        scale,
        offset,
        params: relief_params,
    } = params
    {
        return push_relief_patch_uniforms(
            meshes,
            arena,
            eye,
            &warp.patches,
            relief_params,
            scale,
            offset,
            opacity,
        );
    }
    let mut patch_offsets = Vec::with_capacity(warp.patches.len());
    for patch in &warp.patches {
        let offset = (patch.mesh_key.layout == expected_layout)
            .then(|| meshes.peek(&patch.mesh_key))
            .flatten()
            .map(|mesh| {
                let offset_eye = (mesh.origin_ecef_m - eye).as_vec3().to_array();
                match params {
                    PreparedTrackParams::Display | PreparedTrackParams::Relief { .. } => {
                        unreachable!("handled above")
                    }
                    PreparedTrackParams::Scientific {
                        scale,
                        offset,
                        stretch_min,
                        stretch_inv_range,
                        stretch_mode,
                        invert_colormap,
                    } => arena.push(&ScientificPatchUniform {
                        offset_eye,
                        opacity,
                        uv_rect: patch.uv_rect,
                        scale,
                        offset,
                        stretch_min,
                        stretch_inv_range,
                        stretch_mode,
                        invert_colormap,
                        mip_count: patch.texture.mip_level_count.max(1),
                        _pad0: 0,
                    }),
                    PreparedTrackParams::Categorical {
                        has_nodata,
                        nodata_value,
                    } => arena.push(&CategoricalPatchUniform {
                        offset_eye,
                        opacity,
                        uv_rect: patch.uv_rect,
                        has_nodata,
                        nodata_value,
                        _pad0: 0,
                        _pad1: 0,
                    }),
                }
            });
        patch_offsets.push(offset);
    }
    patch_offsets
}

/// Borrowed GPU resources shared across direct-track overlay pass recording.
pub(super) struct DirectDrawCtx<'a> {
    pub(super) meshes: &'a OverlayMeshPool,
    pub(super) palettes: &'a PaletteCache,
    pub(super) pipelines: &'a OverlayPipelines,
    pub(super) arena: &'a DynamicUniformArena,
    pub(super) bind_groups: &'a TileBindGroupCache,
}

/// Record one direct overlay layer inside an already-open depth-less color
/// render pass (`@group(0)` camera already bound).
pub(super) fn record_direct_layer<'a>(
    pass: &mut wgpu::RenderPass<'a>,
    track: &DrawOverlayTrack,
    warp: &'a WarpPatchSet,
    patch_offsets: &[Option<u32>],
    ctx: &DirectDrawCtx<'a>,
) {
    let Some(bindings) = LayerDrawBindings::resolve(track, ctx.pipelines, ctx.arena, ctx.palettes)
    else {
        return;
    };

    let mut pipeline_bound = false;
    let mut last_index_key: Option<(u32, bool)> = None;
    let mut last_tex_id: Option<u64> = None;

    for (patch, &dyn_offset) in warp.patches.iter().zip(patch_offsets.iter()) {
        if patch.mesh_key.layout != bindings.expected_layout {
            continue;
        }
        let Some(dyn_offset) = dyn_offset else {
            continue;
        };
        let Some(mesh) = ctx.meshes.peek(&patch.mesh_key) else {
            continue;
        };
        let Some(tex_bg) = bindings.texture_bind_group(ctx.bind_groups, &patch.texture) else {
            continue;
        };

        if !pipeline_bound {
            pass.set_pipeline(bindings.pipeline);
            if let Some(pbg) = bindings.palette_bg {
                pass.set_bind_group(3, pbg, &[]);
            }
            pipeline_bound = true;
        }
        if last_tex_id != Some(patch.texture.tile_id) {
            pass.set_bind_group(2, tex_bg, &[]);
            last_tex_id = Some(patch.texture.tile_id);
        }
        ctx.meshes.draw_indexed_patch(
            pass,
            mesh,
            &mut last_index_key,
            bindings.uniform_bg,
            dyn_offset,
        );
    }
}
