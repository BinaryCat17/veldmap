//! Multi-geocell analytical DEM mosaic (`DrawDemMosaicLayer`) uniform
//! preparation and `Rgba8UnormSrgb` (`blend: None`) scratch-pass recording.
//!
//! Rasterizing every visible `1°×1°` geocell into `rgba_scratch[0]` with
//! `blend: None` (`opacity = 1.0`) preserves natural `PixelIsPoint` `±0.5 px`
//! overlap across adjacent geocells (preventing cracks at COP-DEM's
//! `±50°/60°/70°/75°/80°/85°` latitude-band T-junctions) while guaranteeing
//! zero double-darkening when composited fullscreen once onto the globe.

use veldmap_core::tile::PixelFormat;

use crate::terrain::{
    ReliefBlendMode, ReliefMode, clamp_slope_max_deg, clamp_sun_altitude_deg,
    clamp_sun_azimuth_deg, clamp_z_factor,
};

use super::super::palette_cache::PaletteCache;
use super::super::scissor::compute_patch_sets_scissor_rect;
use super::super::snapshot::{DrawDemMosaicLayer, OverlayVertexLayout};
use super::super::uniforms::{
    CompositeShaderMode, DynamicUniformArena, ReliefBlendShaderMode, ReliefPatchUniform,
    ReliefShaderMode, UniformSlot,
};
use super::band_math::{CompositeUniformSpec, push_composite_uniform};
use super::mesh::OverlayMeshPool;
use super::sanitize_scale_offset;
use super::scratch_epoch::{
    BandMathPassCtx, BandMathUniformCtx, apply_swipe_scissor, begin_color_only_pass,
    color_clear_attachment, record_scratch_single_patches,
};

/// Prepared per-geocell dynamic uniform offsets and swipe-intersected scissor
/// bounds for one [`DrawDemMosaicLayer`].
pub(super) struct PreparedDemMosaic {
    pub(super) scissor: Option<[u32; 4]>,
    pub(super) geocell_offsets: Vec<Vec<Option<u32>>>,
    pub(super) composite_offset: Option<u32>,
    pub(super) multiply_blend: bool,
}

pub(super) fn push_dem_mosaic_uniforms(
    ctx: &BandMathUniformCtx<'_>,
    arena: &mut DynamicUniformArena,
    layer_id: u64,
    dm: &DrawDemMosaicLayer,
    opacity: f32,
) -> PreparedDemMosaic {
    let multiply_blend = dm.relief.mode == ReliefMode::Hillshade
        && dm.relief.blend_mode == ReliefBlendMode::Multiply;
    let projected = (opacity > 0.001 && dm.has_patches())
        .then(|| {
            compute_patch_sets_scissor_rect(
                &ctx.snapshot.camera,
                ctx.width,
                ctx.height,
                dm.warp_patch_sets(),
            )
        })
        .flatten();
    let Some(scissor) = apply_swipe_scissor(projected, ctx.swipe, layer_id, ctx.width, ctx.height)
    else {
        return PreparedDemMosaic {
            scissor: None,
            geocell_offsets: Vec::new(),
            composite_offset: None,
            multiply_blend,
        };
    };

    let effective_blend = if multiply_blend {
        ReliefBlendMode::Multiply
    } else {
        ReliefBlendMode::Normal
    };
    let sun_azimuth_rad = clamp_sun_azimuth_deg(dm.relief.sun_azimuth_deg).to_radians();
    let sun_altitude_rad = clamp_sun_altitude_deg(dm.relief.sun_altitude_deg).to_radians();
    let z_factor = clamp_z_factor(dm.relief.z_factor);
    let slope_inv_max_deg = 1.0 / clamp_slope_max_deg(dm.relief.slope_max_deg);
    let relief_mode = ReliefShaderMode::from_mode(dm.relief.mode).as_u32();
    let blend_mode = ReliefBlendShaderMode::from_blend(effective_blend).as_u32();
    let invert_colormap = u32::from(dm.relief.invert_colormap);

    let mut geocell_offsets = Vec::with_capacity(dm.geocells.len());
    for geocell in &dm.geocells {
        let (scale, offset) = sanitize_scale_offset(geocell.scale, geocell.offset);
        let mut offsets = Vec::with_capacity(geocell.warp.patches.len());
        for patch in &geocell.warp.patches {
            let off = (patch.mesh_key.layout == OverlayVertexLayout::Relief)
                .then(|| ctx.meshes.peek(&patch.mesh_key))
                .flatten()
                .map(|mesh| {
                    let offset_eye = (mesh.origin_ecef_m - ctx.eye).as_vec3().to_array();
                    arena.push(&ReliefPatchUniform {
                        offset_eye,
                        // Scratch pass writes full-alpha straight color (or linear
                        // shadow factor when `multiply_blend`); outer layer opacity
                        // applies once during the fullscreen composite pass.
                        opacity: 1.0,
                        uv_rect: patch.uv_rect,
                        scale,
                        offset,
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
        geocell_offsets.push(offsets);
    }

    let comp_mode = if multiply_blend {
        CompositeShaderMode::Rgba0Multiply
    } else {
        CompositeShaderMode::Rgba0Passthrough
    };
    let composite_offset =
        push_composite_uniform(arena, CompositeUniformSpec::new(comp_mode, opacity));

    PreparedDemMosaic {
        scissor: Some(scissor),
        geocell_offsets,
        composite_offset: Some(composite_offset),
        multiply_blend,
    }
}

/// Rasterize all visible `DemMosaic` geocells into `rgba_scratch[0]` using
/// `blend: None` overwrite, clipped to the swipe-intersected union scissor rect.
pub(super) fn record_dem_mosaic_scratch_passes<'a>(
    meshes: &'a OverlayMeshPool,
    palettes: &'a PaletteCache,
    encoder: &mut wgpu::CommandEncoder,
    prepared: &PreparedDemMosaic,
    dm: &'a DrawDemMosaicLayer,
    ctx: &BandMathPassCtx<'a>,
) -> bool {
    let Some([sx, sy, sw, sh]) = prepared.scissor else {
        return false;
    };
    let rgba_views = ctx.scratch.rgba_views();
    if rgba_views.is_empty() {
        return false;
    }
    let palette_bg = if dm.relief.mode == ReliefMode::Slope {
        palettes
            .colormap_bind_group(dm.relief.colormap)
            .unwrap_or_else(|| palettes.dummy_bind_group())
    } else {
        palettes.dummy_bind_group()
    };

    let attachments = [color_clear_attachment(
        &rgba_views[0],
        wgpu::Color::TRANSPARENT,
    )];
    let mut pass = begin_color_only_pass(
        encoder,
        "dem-mosaic Rgba8UnormSrgb relief scratch pass",
        &attachments,
    );
    pass.set_scissor_rect(sx, sy, sw, sh);
    pass.set_pipeline(&ctx.pipelines.relief_scratch);
    pass.set_bind_group(0, ctx.camera_bg, &[]);
    pass.set_bind_group(3, palette_bg, &[]);

    for (geocell, offsets) in dm.geocells.iter().zip(prepared.geocell_offsets.iter()) {
        if geocell.warp.is_empty() {
            continue;
        }
        record_scratch_single_patches(
            meshes,
            &mut pass,
            &geocell.warp.patches,
            offsets,
            ctx.arena,
            UniformSlot::Relief,
            |t| ctx.bind_groups.get(t, PixelFormat::R32Float),
        );
    }

    true
}
