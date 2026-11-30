//! Multi-scene `DisplayMosaic` (`DrawDisplayMosaicLayer`) and multi-geocell
//! analytical `DemMosaic` (`DrawDemMosaicLayer`) uniform preparation and
//! `Rgba8UnormSrgb` (`blend: None`) scratch-pass recording.
//!
//! - `DisplayMosaic`: rasterizes overlapping `Rgba8UnormSrgb` scenes back-to-front
//!   into `rgba_scratch[0]` (`blend: None`, `opacity = 1.0`) and composites once
//!   via `Rgba0Passthrough` so overlapping tiles never double-blend at `opacity < 1.0`.
//! - `DemMosaic`: rasterizes every visible `1 deg x 1 deg` geocell into
//!   `rgba_scratch[0]` with `blend: None` (`opacity = 1.0`), preserving natural
//!   `PixelIsPoint` `+/-0.5 px` overlap across adjacent geocells (preventing
//!   cracks at COP-DEM latitude-band T-junctions) while guaranteeing zero
//!   double-darkening when composited fullscreen once onto the globe.

use veldmap_core::tile::PixelFormat;

use crate::terrain::{ReliefBlendMode, ReliefMode};

use super::super::palette_cache::PaletteCache;
use super::super::snapshot::{DrawDemMosaicLayer, DrawDisplayEpoch, DrawDisplayMosaicLayer};
use super::super::uniforms::{CompositeShaderMode, DynamicUniformArena, UniformSlot};
use super::band_math::{CompositeUniformSpec, push_composite_uniform};
use super::direct::{
    PreparedReliefParams, push_display_patch_uniforms, push_relief_patch_uniforms,
};
use super::mesh::OverlayMeshPool;
use super::scratch_epoch::{
    BandMathPassCtx, BandMathUniformCtx, begin_color_only_pass, color_clear_attachment,
    record_scratch_single_patches,
};

/// Prepared per-scene dynamic uniform offsets and scissor bounds for one
/// [`DrawDisplayMosaicLayer`] (`Rgba8UnormSrgb` `blend: None` scratch + single
/// `Rgba0Passthrough` composite).
pub(super) struct PreparedDisplayMosaic {
    pub(super) scissor: Option<[u32; 4]>,
    pub(super) scene_offsets: Vec<Vec<Option<u32>>>,
    pub(super) composite_offset: Option<u32>,
}

pub(super) fn push_display_mosaic_uniforms(
    ctx: &BandMathUniformCtx<'_>,
    arena: &mut DynamicUniformArena,
    layer_id: u64,
    clip_override: Option<[u32; 4]>,
    dm: &DrawDisplayMosaicLayer,
    opacity: f32,
) -> PreparedDisplayMosaic {
    let Some(scissor) = ctx.resolve_scissor_or_clip(
        layer_id,
        clip_override,
        opacity,
        dm.has_patches(),
        dm.warp_patch_sets(),
    ) else {
        return PreparedDisplayMosaic {
            scissor: None,
            scene_offsets: Vec::new(),
            composite_offset: None,
        };
    };

    let mut scene_offsets = Vec::with_capacity(dm.scenes.len());
    for scene in &dm.scenes {
        scene_offsets.push(push_display_patch_uniforms(
            ctx.meshes,
            arena,
            ctx.eye,
            &scene.patches,
            1.0,
        ));
    }
    let composite_offset = push_composite_uniform(
        arena,
        CompositeUniformSpec::new(CompositeShaderMode::Rgba0Passthrough, opacity),
    );
    PreparedDisplayMosaic {
        scissor: Some(scissor),
        scene_offsets,
        composite_offset: Some(composite_offset),
    }
}

/// Clear `rgba_views[slot_idx]` to transparent and rasterize all non-empty
/// display `scenes` back-to-front using `display_scratch` (`blend: None`),
/// clipped to `scissor`.
///
/// Always opens the `LoadOp::Clear(wgpu::Color::TRANSPARENT)` pass even when
/// `scenes` has no patches (required for `DirectDisplay` cross-fade when one
/// epoch is empty), guarding only scissor/pipeline binding and patch recording
/// on non-empty scenes.
#[expect(
    clippy::too_many_arguments,
    reason = "internal helper shared by DisplayMosaic and DirectDisplay cross-fade scratch passes"
)]
pub(super) fn record_display_scratch_slot<'a>(
    meshes: &'a OverlayMeshPool,
    encoder: &mut wgpu::CommandEncoder,
    slot_idx: usize,
    scissor: [u32; 4],
    scenes: &'a [DrawDisplayEpoch],
    scene_offsets: &[Vec<Option<u32>>],
    pass_label: &'static str,
    ctx: &BandMathPassCtx<'a>,
) -> bool {
    let Some(target_view) = ctx.scratch.rgba_views().get(slot_idx) else {
        return false;
    };
    let [sx, sy, sw, sh] = scissor;
    let attachments = [color_clear_attachment(
        target_view,
        wgpu::Color::TRANSPARENT,
    )];
    let mut pass = begin_color_only_pass(encoder, pass_label, &attachments);
    if scenes.iter().any(|s| !s.is_empty()) {
        pass.set_scissor_rect(sx, sy, sw, sh);
        pass.set_pipeline(&ctx.pipelines.display_scratch);
        pass.set_bind_group(0, ctx.camera_bg, &[]);
        for (scene, offsets) in scenes.iter().zip(scene_offsets.iter()) {
            if scene.is_empty() {
                continue;
            }
            record_scratch_single_patches(
                meshes,
                &mut pass,
                &scene.patches,
                offsets,
                ctx.arena,
                UniformSlot::Overlay,
                |t| ctx.bind_groups.get(t, PixelFormat::Rgba8UnormSrgb),
            );
        }
    }
    true
}

/// Rasterize all visible `DisplayMosaic` scenes back-to-front into
/// `rgba_scratch[0]` using `blend: None` overwrite, clipped to `scissor`.
pub(super) fn record_display_mosaic_scratch_passes<'a>(
    meshes: &'a OverlayMeshPool,
    encoder: &mut wgpu::CommandEncoder,
    prepared: &PreparedDisplayMosaic,
    dm: &'a DrawDisplayMosaicLayer,
    ctx: &BandMathPassCtx<'a>,
) -> bool {
    let Some(scissor) = prepared.scissor else {
        return false;
    };
    record_display_scratch_slot(
        meshes,
        encoder,
        0,
        scissor,
        &dm.scenes,
        &prepared.scene_offsets,
        "display-mosaic Rgba8UnormSrgb scratch pass",
        ctx,
    )
}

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
    clip_override: Option<[u32; 4]>,
    dm: &DrawDemMosaicLayer,
    opacity: f32,
) -> PreparedDemMosaic {
    let multiply_blend = dm.relief.mode == ReliefMode::Hillshade
        && dm.relief.blend_mode == ReliefBlendMode::Multiply;
    let Some(scissor) = ctx.resolve_scissor_or_clip(
        layer_id,
        clip_override,
        opacity,
        dm.has_patches(),
        dm.warp_patch_sets(),
    ) else {
        return PreparedDemMosaic {
            scissor: None,
            geocell_offsets: Vec::new(),
            composite_offset: None,
            multiply_blend,
        };
    };

    let params = PreparedReliefParams::from_track_params(&dm.relief);
    let mut geocell_offsets = Vec::with_capacity(dm.geocells.len());
    for geocell in &dm.geocells {
        // Scratch pass writes full-alpha straight color (or linear shadow
        // factor when `multiply_blend`); outer layer opacity applies once
        // during the fullscreen composite pass.
        geocell_offsets.push(push_relief_patch_uniforms(
            ctx.meshes,
            arena,
            ctx.eye,
            &geocell.warp.patches,
            params,
            geocell.scale,
            geocell.offset,
            1.0,
        ));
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
