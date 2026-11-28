//! Single-epoch multi-asset screen-space `BandMath` uniform preparation,
//! scratch-pass dispatch, and shared scissored fullscreen composite recording.

use crate::band_math::clamp_rgb_gamma;
use crate::colormap::ColormapId;

use super::super::palette_cache::PaletteCache;
use super::super::scissor::compute_band_math_scissor_rect;
use super::super::snapshot::DrawBandMathLayer;
use super::super::swipe::ResolvedSwipe;
use super::super::uniforms::{
    BandMathCompositeUniform, CompositeShaderMode, DynamicUniformArena, UniformSlot,
};
use super::mesh::OverlayMeshPool;
use super::safe_inv_range;
use super::scratch_epoch::{
    BandMathPassCtx, BandMathUniformCtx, PreparedBandEpoch, apply_swipe_scissor,
    empty_prepared_epoch, push_band_epoch_uniforms, record_band_epoch_scratch,
};

/// Prepared dynamic uniform offsets and clamped scissor bounds for one
/// `BandMath` layer.
pub(super) struct PreparedBandMath {
    pub(super) scissor: Option<[u32; 4]>,
    pub(super) epoch: PreparedBandEpoch,
    pub(super) composite_offset: Option<u32>,
    pub(super) colormap: ColormapId,
}

pub(super) fn push_band_math_uniforms(
    ctx: &BandMathUniformCtx<'_>,
    arena: &mut DynamicUniformArena,
    layer_id: u64,
    bm: &DrawBandMathLayer,
    use_mrt: bool,
    opacity: f32,
    swipe: Option<ResolvedSwipe>,
) -> PreparedBandMath {
    let has_required_bands = opacity > 0.001 && bm.bands.len() >= bm.formula.required_bands();
    let projected_scissor = has_required_bands
        .then(|| compute_band_math_scissor_rect(&ctx.snapshot.camera, ctx.width, ctx.height, bm))
        .flatten();
    let scissor = apply_swipe_scissor(projected_scissor, swipe, layer_id, ctx.width, ctx.height);
    if scissor.is_none() {
        return PreparedBandMath {
            scissor: None,
            epoch: empty_prepared_epoch(),
            composite_offset: None,
            colormap: bm.colormap,
        };
    }

    let epoch = push_band_epoch_uniforms(
        ctx.meshes,
        arena,
        ctx.eye,
        bm.active_bands(),
        bm.scl.as_ref(),
        bm.scl_mask_enabled,
        use_mrt,
    );
    let (stretch_min, stretch_inv_range) = safe_inv_range(bm.stretch_min, bm.stretch_max);
    let (r_min, r_inv) = safe_inv_range(bm.rgb_min[0], bm.rgb_max[0]);
    let (g_min, g_inv) = safe_inv_range(bm.rgb_min[1], bm.rgb_max[1]);
    let (b_min, b_inv) = safe_inv_range(bm.rgb_min[2], bm.rgb_max[2]);
    let inv_gamma = 1.0 / clamp_rgb_gamma(bm.rgb_gamma);
    let composite_offset = arena.push(&BandMathCompositeUniform {
        opacity,
        mode: CompositeShaderMode::from_formula(bm.formula).as_u32(),
        stretch_min,
        stretch_inv_range,
        rgb_min: [r_min, g_min, b_min, inv_gamma],
        rgb_inv_range: [r_inv, g_inv, b_inv, 0.0],
        invert_colormap: u32::from(bm.invert_colormap),
        scl_mask_enabled: u32::from(epoch.has_active_mask),
        scl_mask_bits: bm.scl_mask_bits,
        diff_slot: 0,
    });

    PreparedBandMath {
        scissor,
        epoch,
        composite_offset: Some(composite_offset),
        colormap: bm.colormap,
    }
}

pub(super) fn record_scratch_passes<'a>(
    meshes: &'a OverlayMeshPool,
    encoder: &mut wgpu::CommandEncoder,
    prepared: &PreparedBandMath,
    bm: &'a DrawBandMathLayer,
    ctx: &BandMathPassCtx<'a>,
) -> bool {
    let Some(scissor) = prepared.scissor else {
        return false;
    };
    if bm.bands.len() < bm.formula.required_bands() {
        return false;
    }
    record_band_epoch_scratch(
        meshes,
        encoder,
        scissor,
        bm.active_bands(),
        bm.scl.as_ref(),
        &prepared.epoch,
        ctx,
    )
}

/// Draw parameters for a scissored fullscreen composite draw.
pub(super) struct CompositeDrawSpec {
    pub(super) scissor: Option<[u32; 4]>,
    pub(super) composite_offset: Option<u32>,
    /// Scientific colormap LUT bound on `@group(2)`, or `None` to bind the
    /// immutable dummy palette LUT for RGB-only cross-fade modes.
    pub(super) colormap: Option<ColormapId>,
    pub(super) use_rgba_scratch: bool,
    pub(super) viewport: [u32; 2],
}

pub(super) fn record_composite_draw<'a>(
    palettes: &'a PaletteCache,
    pass: &mut wgpu::RenderPass<'a>,
    spec: CompositeDrawSpec,
    ctx: &BandMathPassCtx<'a>,
) {
    let (Some([sx, sy, sw, sh]), Some(comp_offset)) = (spec.scissor, spec.composite_offset) else {
        return;
    };
    let Some(scratch_bg) = ctx.scratch.composite_bind_group() else {
        return;
    };
    let palette_bg = match spec.colormap {
        Some(cmap) => {
            let Some(bg) = palettes.colormap_bind_group(cmap) else {
                return;
            };
            bg
        }
        None => palettes.dummy_bind_group(),
    };
    let rgba_bg = if spec.use_rgba_scratch {
        let Some(bg) = ctx.scratch.rgba_bind_group() else {
            return;
        };
        bg
    } else {
        ctx.scratch.dummy_rgba_bind_group()
    };

    pass.set_scissor_rect(sx, sy, sw, sh);
    pass.set_pipeline(&ctx.pipelines.composite);
    pass.set_bind_group(0, scratch_bg, &[]);
    pass.set_bind_group(
        1,
        ctx.arena.bind_group(UniformSlot::BandMathComposite),
        &[comp_offset],
    );
    pass.set_bind_group(2, palette_bg, &[]);
    pass.set_bind_group(3, rgba_bg, &[]);
    pass.draw(0..3, 0..1);
    pass.set_scissor_rect(0, 0, spec.viewport[0], spec.viewport[1]);
}
