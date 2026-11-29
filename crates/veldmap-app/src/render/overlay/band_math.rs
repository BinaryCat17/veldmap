//! Single-epoch multi-asset screen-space `BandMath` uniform preparation,
//! scratch-pass dispatch, shared [`BandMathCompositeUniform`] packing, and
//! scissored fullscreen composite recording.

use crate::band_math::clamp_rgb_gamma;
use crate::colormap::ColormapId;

use super::super::palette_cache::PaletteCache;
use super::super::scissor::compute_band_math_scissor_rect;
use super::super::snapshot::DrawBandMathLayer;
use super::super::uniforms::{
    BandMathCompositeUniform, CompositeShaderMode, DynamicUniformArena, UniformSlot,
};
use super::mesh::OverlayMeshPool;
use super::safe_inv_range;
use super::scratch_epoch::{
    BandMathPassCtx, BandMathUniformCtx, PreparedBandEpoch, apply_swipe_scissor,
    empty_prepared_epoch, push_band_epoch_uniforms, record_band_epoch_scratch,
};

/// Shared inputs for packing and pushing one [`BandMathCompositeUniform`]
/// across single-epoch `BandMath`, dual-epoch `TemporalDiff`, and RGB
/// `TemporalCrossFade` (both Epoch A bake and final composite).
pub(super) struct CompositeUniformSpec {
    pub(super) mode: CompositeShaderMode,
    pub(super) opacity: f32,
    pub(super) stretch_min: f32,
    pub(super) stretch_max: f32,
    pub(super) rgb_min: [f32; 3],
    pub(super) rgb_max: [f32; 3],
    pub(super) rgb_gamma: f32,
    pub(super) blend_t: f32,
    pub(super) invert_colormap: bool,
    pub(super) has_active_mask: bool,
    pub(super) scl_mask_bits: u32,
    pub(super) diff_slot: u32,
}

impl CompositeUniformSpec {
    pub(super) const fn new(mode: CompositeShaderMode, opacity: f32) -> Self {
        Self {
            mode,
            opacity,
            stretch_min: 0.0,
            stretch_max: 1.0,
            rgb_min: [0.0; 3],
            rgb_max: [1.0; 3],
            rgb_gamma: 1.0,
            blend_t: 0.0,
            invert_colormap: false,
            has_active_mask: false,
            scl_mask_bits: 0,
            diff_slot: 0,
        }
    }
}

pub(super) fn push_composite_uniform(
    arena: &mut DynamicUniformArena,
    spec: CompositeUniformSpec,
) -> u32 {
    let (stretch_min, stretch_inv_range) = safe_inv_range(spec.stretch_min, spec.stretch_max);
    let (r_min, r_inv) = safe_inv_range(spec.rgb_min[0], spec.rgb_max[0]);
    let (g_min, g_inv) = safe_inv_range(spec.rgb_min[1], spec.rgb_max[1]);
    let (b_min, b_inv) = safe_inv_range(spec.rgb_min[2], spec.rgb_max[2]);
    let inv_gamma = 1.0 / clamp_rgb_gamma(spec.rgb_gamma);
    arena.push(&BandMathCompositeUniform {
        opacity: spec.opacity,
        mode: spec.mode.as_u32(),
        stretch_min,
        stretch_inv_range,
        rgb_min: [r_min, g_min, b_min, inv_gamma],
        rgb_inv_range: [r_inv, g_inv, b_inv, spec.blend_t.clamp(0.0, 1.0)],
        invert_colormap: u32::from(spec.invert_colormap),
        scl_mask_enabled: u32::from(spec.has_active_mask),
        scl_mask_bits: spec.scl_mask_bits,
        diff_slot: spec.diff_slot,
    })
}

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
) -> PreparedBandMath {
    let projected_scissor = (opacity > 0.001 && bm.is_ready())
        .then(|| compute_band_math_scissor_rect(&ctx.snapshot.camera, ctx.width, ctx.height, bm))
        .flatten();
    let scissor = apply_swipe_scissor(
        projected_scissor,
        ctx.swipe,
        layer_id,
        ctx.width,
        ctx.height,
    );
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
        bm.epoch.scl.as_ref(),
        bm.scl_mask_enabled,
        use_mrt,
    );
    let composite_offset = push_composite_uniform(
        arena,
        CompositeUniformSpec {
            stretch_min: bm.stretch_min,
            stretch_max: bm.stretch_max,
            rgb_min: bm.rgb_min,
            rgb_max: bm.rgb_max,
            rgb_gamma: bm.rgb_gamma,
            invert_colormap: bm.invert_colormap,
            has_active_mask: epoch.has_active_mask,
            scl_mask_bits: bm.scl_mask_bits,
            ..CompositeUniformSpec::new(CompositeShaderMode::from_formula(bm.formula), opacity)
        },
    );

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
    if !bm.is_ready() {
        return false;
    }
    record_band_epoch_scratch(
        meshes,
        encoder,
        scissor,
        bm.active_bands(),
        bm.epoch.scl.as_ref(),
        &prepared.epoch,
        ctx,
    )
}

/// Draw parameters for a scissored fullscreen composite draw.
pub(super) struct CompositeDrawSpec {
    pub(super) scissor: Option<[u32; 4]>,
    pub(super) composite_offset: Option<u32>,
    /// Scientific colormap LUT bound on `@group(2)`, or `None` to bind the
    /// immutable dummy palette LUT for RGB-only cross-fade / DEM mosaic modes.
    pub(super) colormap: Option<ColormapId>,
    pub(super) use_rgba_scratch: bool,
    /// When `true`, composite using shadow-calibrated linear-light Multiply
    /// (`composite_multiply`) instead of standard alpha blending (`composite`).
    pub(super) multiply_blend: bool,
    pub(super) viewport: [u32; 2],
}

/// Bound 4-group inputs for a scissored fullscreen composite triangle draw.
pub(super) struct CompositeFullscreenDraw<'a> {
    pub(super) pipeline: &'a wgpu::RenderPipeline,
    pub(super) scissor: [u32; 4],
    pub(super) scratch_bg: &'a wgpu::BindGroup,
    pub(super) arena: &'a DynamicUniformArena,
    pub(super) comp_offset: u32,
    pub(super) palette_bg: &'a wgpu::BindGroup,
    pub(super) rgba_bg: &'a wgpu::BindGroup,
}

/// Bind all 4 composite bind groups (`@group(0)` scratch, `@group(1)` dynamic
/// composite uniform, `@group(2)` palette LUT, `@group(3)` RGBA scratch or
/// dummy) and issue a scissored fullscreen triangle draw.
pub(super) fn record_composite_fullscreen_draw<'a>(
    pass: &mut wgpu::RenderPass<'a>,
    draw: CompositeFullscreenDraw<'a>,
) {
    let [sx, sy, sw, sh] = draw.scissor;
    pass.set_scissor_rect(sx, sy, sw, sh);
    pass.set_pipeline(draw.pipeline);
    pass.set_bind_group(0, draw.scratch_bg, &[]);
    pass.set_bind_group(
        1,
        draw.arena.bind_group(UniformSlot::BandMathComposite),
        &[draw.comp_offset],
    );
    pass.set_bind_group(2, draw.palette_bg, &[]);
    pass.set_bind_group(3, draw.rgba_bg, &[]);
    pass.draw(0..3, 0..1);
}

pub(super) fn record_composite_draw<'a>(
    palettes: &'a PaletteCache,
    pass: &mut wgpu::RenderPass<'a>,
    spec: CompositeDrawSpec,
    ctx: &BandMathPassCtx<'a>,
) {
    let (Some(scissor), Some(comp_offset)) = (spec.scissor, spec.composite_offset) else {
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

    let pipeline = if spec.multiply_blend {
        &ctx.pipelines.composite_multiply
    } else {
        &ctx.pipelines.composite
    };
    record_composite_fullscreen_draw(
        pass,
        CompositeFullscreenDraw {
            pipeline,
            scissor,
            scratch_bg,
            arena: ctx.arena,
            comp_offset,
            palette_bg,
            rgba_bg,
        },
    );
    pass.set_scissor_rect(0, 0, spec.viewport[0], spec.viewport[1]);
}
