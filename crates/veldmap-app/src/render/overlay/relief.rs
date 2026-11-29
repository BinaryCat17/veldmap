//! Analytical terrain relief (`Hillshade`, `Slope`, `Aspect`) uniform
//! preparation and Pass-2 warp-mesh draw recording.

use veldmap_core::glam::DVec3;
use veldmap_core::tile::PixelFormat;

use crate::colormap::ColormapId;
use crate::terrain::{
    ReliefBlendMode, ReliefMode, clamp_slope_max_deg, clamp_sun_altitude_deg,
    clamp_sun_azimuth_deg, clamp_z_factor,
};

use super::super::snapshot::WarpPatchSet;
use super::super::uniforms::{
    DynamicUniformArena, ReliefBlendShaderMode, ReliefPatchUniform, ReliefShaderMode, UniformSlot,
};
use super::direct::DirectDrawCtx;
use super::mesh::OverlayMeshPool;
use super::sanitize_scale_offset;

#[derive(Clone, Copy)]
pub(super) struct ReliefDrawParams {
    pub(super) scale: f32,
    pub(super) offset: f32,
    pub(super) mode: ReliefMode,
    pub(super) blend_mode: ReliefBlendMode,
    pub(super) sun_azimuth_deg: f32,
    pub(super) sun_altitude_deg: f32,
    pub(super) z_factor: f32,
    pub(super) slope_max_deg: f32,
    pub(super) colormap: ColormapId,
    pub(super) invert_colormap: bool,
}

/// Push per-patch [`ReliefPatchUniform`] entries for one terrain relief layer.
pub(super) fn push_relief_uniforms(
    meshes: &OverlayMeshPool,
    arena: &mut DynamicUniformArena,
    eye: DVec3,
    params: ReliefDrawParams,
    warp: &WarpPatchSet,
    opacity: f32,
) -> Vec<Option<u32>> {
    if opacity <= 0.001 {
        return Vec::new();
    }
    let (safe_scale, safe_offset) = sanitize_scale_offset(params.scale, params.offset);
    let sun_azimuth_rad = clamp_sun_azimuth_deg(params.sun_azimuth_deg).to_radians();
    let sun_altitude_rad = clamp_sun_altitude_deg(params.sun_altitude_deg).to_radians();
    let z_factor = clamp_z_factor(params.z_factor);
    let slope_inv_max_deg = 1.0 / clamp_slope_max_deg(params.slope_max_deg);
    let relief_mode = ReliefShaderMode::from_mode(params.mode).as_u32();
    let effective_blend = if params.mode == ReliefMode::Hillshade {
        params.blend_mode
    } else {
        ReliefBlendMode::Normal
    };
    let blend_mode = ReliefBlendShaderMode::from_blend(effective_blend).as_u32();
    let invert_colormap = u32::from(params.invert_colormap);

    let mut offsets = Vec::with_capacity(warp.patches.len());
    for patch in &warp.patches {
        let off = meshes.peek(&patch.mesh_key).map(|mesh| {
            let offset_eye = (mesh.origin_ecef_m - eye).as_vec3().to_array();
            arena.push(&ReliefPatchUniform {
                offset_eye,
                opacity,
                uv_rect: patch.uv_rect,
                scale: safe_scale,
                offset: safe_offset,
                sun_azimuth_rad,
                sun_altitude_rad,
                z_factor,
                slope_inv_max_deg,
                relief_mode,
                blend_mode,
                carrier_level: u32::from(patch.carrier_level),
                invert_colormap,
                _pad0: 0,
                _pad1: 0,
            })
        });
        offsets.push(off);
    }
    offsets
}

/// Record one analytical terrain relief layer inside an already-open depth-less
/// color render pass (`@group(0)` camera already bound).
pub(super) fn record_relief_layer<'a>(
    pass: &mut wgpu::RenderPass<'a>,
    params: ReliefDrawParams,
    warp: &'a WarpPatchSet,
    patch_offsets: &[Option<u32>],
    ctx: &DirectDrawCtx<'a>,
) {
    let pipeline =
        if params.mode == ReliefMode::Hillshade && params.blend_mode == ReliefBlendMode::Multiply {
            &ctx.pipelines.relief_multiply
        } else {
            &ctx.pipelines.relief_alpha
        };
    let palette_bg = ctx
        .palettes
        .colormap_bind_group(params.colormap)
        .unwrap_or_else(|| ctx.palettes.dummy_bind_group());
    let uniform_bg = ctx.arena.bind_group(UniformSlot::Relief);

    let mut pipeline_bound = false;
    let mut last_index_key: Option<(u32, bool)> = None;
    let mut last_tex_id: Option<u64> = None;

    for (patch, &dyn_offset) in warp.patches.iter().zip(patch_offsets.iter()) {
        let Some(dyn_offset) = dyn_offset else {
            continue;
        };
        let Some(mesh) = ctx.meshes.peek(&patch.mesh_key) else {
            continue;
        };
        let Some(tex_bg) = ctx.bind_groups.get(&patch.texture, PixelFormat::R32Float) else {
            continue;
        };

        if !pipeline_bound {
            pass.set_pipeline(pipeline);
            pass.set_bind_group(3, palette_bg, &[]);
            pipeline_bound = true;
        }
        if last_tex_id != Some(patch.texture.tile_id) {
            pass.set_bind_group(2, tex_bg, &[]);
            last_tex_id = Some(patch.texture.tile_id);
        }
        ctx.meshes
            .draw_indexed_patch(pass, mesh, &mut last_index_key, uniform_bg, dyn_offset);
    }
}
