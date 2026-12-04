//! Single-epoch multi-asset screen-space `BandMath` uniform preparation,
//! scratch-pass dispatch, shared [`BandMathCompositeUniform`] &
//! [`ScratchPresentUniform`] packing, and scissored fullscreen composite /
//! present recording.

use veldmap_core::expr::{CompiledBandExpr, DiffSign, VM_CONST_VEC4_COUNT, VM_OP_VEC4_COUNT};

use crate::band_math::clamp_rgb_gamma;
use crate::colormap::ColormapId;

use super::super::palette_cache::PaletteCache;
use super::super::snapshot::{
    DrawBandEpoch, DrawBandMathLayer, DrawBandMathMode, DrawQaMaskConfig,
};
use super::super::uniforms::{
    BandMathCompositeMode, BandMathCompositeUniform, DynamicUniformArena, ScratchPresentMode,
    ScratchPresentUniform, UniformSlot,
};
use super::mesh::OverlayMeshPool;
use super::safe_inv_range;
use super::scratch_epoch::{
    BandMathUniformCtx, PreparedBandEpoch, ScratchPassCtx, begin_color_only_pass,
    color_clear_attachment, color_load_attachment, push_band_epoch_uniforms,
    record_band_epoch_scratch,
};

/// Upper `rgb_max` reflectance bound at or below which physical linear RGB
/// enables the C1 highlight roll-off shoulder (covers built-in `0.30` True
/// Color, `0.35` custom default, and `0.45` NIR/SWIR false-color presets while
/// letting manual full-range `0..1` or unscaled DN stretches reach pure `1.0`).
pub(super) const RGB_SHOULDER_MAX_REFLECTANCE: f32 = 0.55;

pub(super) fn should_enable_rgb_shoulder(rgb_max: [f32; 3], rgb_input_is_srgb: bool) -> bool {
    !rgb_input_is_srgb
        && rgb_max
            .iter()
            .all(|&m| m.is_finite() && m > 0.0 && m <= RGB_SHOULDER_MAX_REFLECTANCE)
}

/// Shared inputs for packing and pushing one [`BandMathCompositeUniform`]
/// across single-epoch `BandMath`, dual-epoch `TemporalDiff`, and `BandMathRgb`
/// scratch bakes.
#[derive(Clone, Copy)]
pub(super) struct CompositeUniformSpec {
    pub(super) mode: BandMathCompositeMode,
    pub(super) expr: Option<CompiledBandExpr>,
    pub(super) opacity: f32,
    pub(super) stretch_min: f32,
    pub(super) stretch_max: f32,
    pub(super) rgb_min: [f32; 3],
    pub(super) rgb_max: [f32; 3],
    pub(super) rgb_gamma: f32,
    pub(super) invert_colormap: bool,
    pub(super) has_active_mask: bool,
    pub(super) diff_slot: u32,
    pub(super) diff_sign: DiffSign,
    pub(super) epoch_a_matte_enabled: bool,
    pub(super) rgb_shoulder_enabled: bool,
}

impl CompositeUniformSpec {
    pub(super) fn from_mode(
        mode: &DrawBandMathMode,
        rgb_input_is_srgb: bool,
        opacity: f32,
    ) -> Self {
        let (shader_mode, expr) = match mode {
            DrawBandMathMode::Scalar(compiled) => {
                (BandMathCompositeMode::ScalarExpr, Some(**compiled))
            }
            DrawBandMathMode::Rgb if rgb_input_is_srgb => {
                (BandMathCompositeMode::RgbCompositeSrgbInput, None)
            }
            DrawBandMathMode::Rgb => (BandMathCompositeMode::RgbComposite, None),
        };
        Self {
            mode: shader_mode,
            expr,
            opacity,
            stretch_min: 0.0,
            stretch_max: 1.0,
            rgb_min: [0.0; 3],
            rgb_max: [1.0; 3],
            rgb_gamma: 1.0,
            invert_colormap: false,
            has_active_mask: false,
            diff_slot: 0,
            diff_sign: DiffSign::PostMinusPre,
            epoch_a_matte_enabled: false,
            rgb_shoulder_enabled: false,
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
    let (ops, consts, op_len) = match spec.expr {
        Some(c) => (c.packed_ops_vec4(), c.packed_consts_vec4(), c.op_len()),
        None => (
            [[0u32; 4]; VM_OP_VEC4_COUNT],
            [[0.0f32; 4]; VM_CONST_VEC4_COUNT],
            0,
        ),
    };
    arena.push(&BandMathCompositeUniform {
        ops,
        consts,
        rgb_min: [r_min, g_min, b_min, inv_gamma],
        rgb_inv_range: [r_inv, g_inv, b_inv, spec.opacity],
        stretch_min,
        stretch_inv_range,
        mode: spec.mode.as_u32(),
        op_len,
        invert_colormap: u32::from(spec.invert_colormap),
        mask_enabled: u32::from(spec.has_active_mask),
        diff_slot: spec.diff_slot,
        diff_sign: spec.diff_sign.as_u32(),
        epoch_a_matte_enabled: u32::from(spec.epoch_a_matte_enabled),
        rgb_shoulder_enabled: u32::from(spec.rgb_shoulder_enabled),
        _pad0: 0,
        _pad1: 0,
    })
}

pub(super) fn push_present_uniform(
    arena: &mut DynamicUniformArena,
    mode: ScratchPresentMode,
    opacity: f32,
    blend_t: f32,
) -> u32 {
    push_present_uniform_with_matte(arena, mode, opacity, blend_t, false)
}

pub(super) fn push_present_uniform_with_matte(
    arena: &mut DynamicUniformArena,
    mode: ScratchPresentMode,
    opacity: f32,
    blend_t: f32,
    qa_matte_sentinel: bool,
) -> u32 {
    arena.push(&ScratchPresentUniform {
        mode: mode.as_u32(),
        opacity,
        blend_t: blend_t.clamp(0.0, 1.0),
        qa_matte_sentinel: u32::from(qa_matte_sentinel),
    })
}

/// Prepared dynamic uniform offsets, per-scene projected AABB scissor, and
/// optional per-scene `Rgba8UnormSrgb` bake uniform offset for one scene inside
/// a multi-scene `BandMath`, `TemporalDiff` Epoch B, or `BandMathRgb` pass.
pub(super) struct PreparedBandMathScene {
    pub(super) scene_idx: usize,
    pub(super) scissor: [u32; 4],
    pub(super) prepared: PreparedBandEpoch,
    pub(super) bake_composite_offset: Option<u32>,
    /// Whether to run `composite_rgba_qa_matte` before `composite_rgba_bake`
    /// to stamp sentinel alpha `128 / 255` on in-footprint QA-masked scalar pixels.
    pub(super) record_qa_matte: bool,
}

/// Prepared dynamic uniform offsets and clamped scissor bounds for one
/// `BandMath` layer (single-scene direct composite or multi-scene `rgba_views[0]`
/// clear-once + `LoadOp::Load` bake + `scratch_present.wgsl` passthrough).
pub(super) struct PreparedBandMath {
    pub(super) scissor: Option<[u32; 4]>,
    pub(super) scenes: Vec<PreparedBandMathScene>,
    pub(super) final_offset: Option<u32>,
    pub(super) use_rgba_present: bool,
    pub(super) colormap: ColormapId,
}

/// Push uniforms for every visible ready scene in `epochs`, intersecting each
/// scene's projected AABB scissor with `layer_scissor`.
pub(super) fn push_visible_band_scenes(
    ctx: &BandMathUniformCtx<'_>,
    arena: &mut DynamicUniformArena,
    layer_scissor: [u32; 4],
    epochs: &[DrawBandEpoch],
    band_count: usize,
    qa_mask: DrawQaMaskConfig,
    mrt_flags: &[bool],
) -> Vec<PreparedBandMathScene> {
    let mut scenes = Vec::new();
    for (scene_idx, epoch) in epochs.iter().enumerate() {
        if !epoch.has_bands(band_count) {
            continue;
        }
        let Some(scene_scissor) = ctx.resolve_scene_scissor(
            layer_scissor,
            epoch.active_warp_patch_sets_for(band_count, qa_mask.enabled),
        ) else {
            continue;
        };
        let use_mrt = mrt_flags.get(scene_idx).copied().unwrap_or(false);
        let prepared = push_band_epoch_uniforms(
            ctx.meshes,
            arena,
            ctx.eye,
            &epoch.bands[..band_count],
            epoch.qa.as_ref(),
            qa_mask,
            use_mrt,
        );
        scenes.push(PreparedBandMathScene {
            scene_idx,
            scissor: scene_scissor,
            prepared,
            bake_composite_offset: None,
            record_qa_matte: false,
        });
    }
    scenes
}

/// Push a per-scene bake [`BandMathCompositeUniform`] (populating each scene's
/// own `has_active_mask` so mixed QA / non-QA scenes never bleed stale mask
/// pixels) into `arena` and store its dynamic offset in
/// `scene.bake_composite_offset`.
pub(super) fn push_scene_bake_uniforms(
    arena: &mut DynamicUniformArena,
    scenes: &mut [PreparedBandMathScene],
    bake_spec: CompositeUniformSpec,
) {
    let is_scalar_bake = bake_spec.mode == BandMathCompositeMode::ScalarExprBake;
    for scene in scenes {
        let bake_offset = push_composite_uniform(
            arena,
            CompositeUniformSpec {
                has_active_mask: scene.prepared.has_active_mask,
                ..bake_spec
            },
        );
        scene.bake_composite_offset = Some(bake_offset);
        scene.record_qa_matte =
            is_scalar_bake && (scene.prepared.has_active_mask || bake_spec.diff_slot != 0);
    }
}

/// Push composite/present uniform(s) for a non-empty `scenes` list:
/// - `scenes.len() == 1`: single-scene direct `BandMathComposite` using
///   `base_spec` with `scenes[0]`'s `has_active_mask` (`use_rgba_present = false`).
/// - `scenes.len() > 1`: per-scene full-alpha (`opacity = 1.0`) bake uniforms
///   stored in `scene.bake_composite_offset` plus one outer
///   `ScratchPresent(Rgba0Passthrough, base_spec.opacity)` uniform
///   (`use_rgba_present = true`, with `qa_matte_sentinel` enabled for scalar bakes).
pub(super) fn push_scenes_composite_or_bake_uniforms(
    arena: &mut DynamicUniformArena,
    scenes: &mut [PreparedBandMathScene],
    base_spec: CompositeUniformSpec,
) -> (u32, bool) {
    if scenes.len() == 1 {
        let composite_offset = push_composite_uniform(
            arena,
            CompositeUniformSpec {
                has_active_mask: scenes[0].prepared.has_active_mask,
                ..base_spec
            },
        );
        return (composite_offset, false);
    }

    let is_scalar = base_spec.mode == BandMathCompositeMode::ScalarExpr;
    let bake_mode = if is_scalar {
        BandMathCompositeMode::ScalarExprBake
    } else {
        base_spec.mode
    };
    push_scene_bake_uniforms(
        arena,
        scenes,
        CompositeUniformSpec {
            mode: bake_mode,
            opacity: 1.0,
            ..base_spec
        },
    );
    let present_offset = push_present_uniform_with_matte(
        arena,
        ScratchPresentMode::Rgba0Passthrough,
        base_spec.opacity,
        0.0,
        is_scalar,
    );
    (present_offset, true)
}

/// Clear `rgba_views[target_slot]` once to transparent and bake each scene in
/// `scenes` back-to-front via `LoadOp::Load` + `composite_rgba_bake`
/// (`blend: None`, 3 bind groups — zero `rgba` read/write hazards).
#[expect(
    clippy::too_many_arguments,
    reason = "internal multi-scene RGBA bake helper shares pass resources across BandMath, TemporalDiff, and TemporalCrossFade"
)]
pub(super) fn bake_band_scenes_to_rgba_slot<'a>(
    meshes: &'a OverlayMeshPool,
    palette_bg: &'a wgpu::BindGroup,
    encoder: &mut wgpu::CommandEncoder,
    target_slot: usize,
    epochs: &'a [DrawBandEpoch],
    band_count: usize,
    scenes: &[PreparedBandMathScene],
    pass_label: &'static str,
    ctx: &ScratchPassCtx<'a>,
) -> bool {
    let rgba_views = ctx.scratch.rgba_views();
    let Some(target_view) = rgba_views.get(target_slot) else {
        return false;
    };
    let Some(scratch_bg) = ctx.scratch.composite_bind_group() else {
        return false;
    };

    // Clear target RGBA scratch once so pixels uncovered/masked by all scenes
    // remain transparent (alpha = 0).
    {
        let attachments = [color_clear_attachment(
            target_view,
            wgpu::Color::TRANSPARENT,
        )];
        let _pass = begin_color_only_pass(encoder, "rgba scratch clear", &attachments);
    }

    for scene in scenes {
        let Some(bake_offset) = scene.bake_composite_offset else {
            continue;
        };
        let Some(epoch) = epochs
            .get(scene.scene_idx)
            .filter(|e| e.has_bands(band_count))
        else {
            continue;
        };
        if !record_band_epoch_scratch(
            meshes,
            encoder,
            scene.scissor,
            &epoch.bands[..band_count],
            epoch.qa.as_ref(),
            &scene.prepared,
            ctx,
        ) {
            continue;
        }
        let attachments = [color_load_attachment(target_view)];
        let mut pass = begin_color_only_pass(encoder, pass_label, &attachments);
        if scene.record_qa_matte {
            record_band_math_fullscreen_draw(
                &mut pass,
                &ctx.pipelines.composite_rgba_qa_matte,
                scene.scissor,
                scratch_bg,
                ctx.arena,
                bake_offset,
                palette_bg,
            );
        }
        record_band_math_fullscreen_draw(
            &mut pass,
            &ctx.pipelines.composite_rgba_bake,
            scene.scissor,
            scratch_bg,
            ctx.arena,
            bake_offset,
            palette_bg,
        );
    }
    true
}

/// Record either a single-scene direct float+mask scratch pass across
/// `layer_scissor` (`!use_rgba_present`) or a multi-scene back-to-front bake
/// into `rgba_views[0]` (`use_rgba_present`).
#[expect(
    clippy::too_many_arguments,
    reason = "internal helper shared by BandMath and TemporalDiff Epoch B scratch passes"
)]
pub(super) fn record_single_or_bake_rgba0_scenes<'a>(
    meshes: &'a OverlayMeshPool,
    palettes: &'a PaletteCache,
    encoder: &mut wgpu::CommandEncoder,
    layer_scissor: [u32; 4],
    epochs: &'a [DrawBandEpoch],
    band_count: usize,
    scenes: &[PreparedBandMathScene],
    use_rgba_present: bool,
    colormap: ColormapId,
    bake_pass_label: &'static str,
    ctx: &ScratchPassCtx<'a>,
) -> bool {
    if !use_rgba_present {
        let Some(scene) = scenes.first() else {
            return false;
        };
        let Some(epoch) = epochs
            .get(scene.scene_idx)
            .filter(|e| e.has_bands(band_count))
        else {
            return false;
        };
        return record_band_epoch_scratch(
            meshes,
            encoder,
            layer_scissor,
            &epoch.bands[..band_count],
            epoch.qa.as_ref(),
            &scene.prepared,
            ctx,
        );
    }

    let palette_bg = palettes
        .colormap_bind_group(colormap)
        .unwrap_or_else(|| palettes.dummy_bind_group());
    bake_band_scenes_to_rgba_slot(
        meshes,
        palette_bg,
        encoder,
        0,
        epochs,
        band_count,
        scenes,
        bake_pass_label,
        ctx,
    )
}

pub(super) fn push_band_math_uniforms(
    ctx: &BandMathUniformCtx<'_>,
    arena: &mut DynamicUniformArena,
    layer_id: u64,
    clip_override: Option<[u32; 4]>,
    bm: &DrawBandMathLayer,
    mrt_flags: &[bool],
    opacity: f32,
) -> PreparedBandMath {
    let Some(layer_scissor) = ctx.resolve_scissor_or_clip(
        layer_id,
        clip_override,
        opacity,
        bm.is_ready(),
        bm.active_warp_patch_sets(),
    ) else {
        return PreparedBandMath {
            scissor: None,
            scenes: Vec::new(),
            final_offset: None,
            use_rgba_present: false,
            colormap: bm.colormap,
        };
    };

    let n = bm.mode.required_bands();
    let mut scenes = push_visible_band_scenes(
        ctx,
        arena,
        layer_scissor,
        &bm.epochs,
        n,
        bm.qa_mask,
        mrt_flags,
    );
    if scenes.is_empty() {
        return PreparedBandMath {
            scissor: None,
            scenes,
            final_offset: None,
            use_rgba_present: false,
            colormap: bm.colormap,
        };
    }

    let (final_offset, use_rgba_present) = push_scenes_composite_or_bake_uniforms(
        arena,
        &mut scenes,
        CompositeUniformSpec {
            stretch_min: bm.stretch_min,
            stretch_max: bm.stretch_max,
            rgb_min: bm.rgb_min,
            rgb_max: bm.rgb_max,
            rgb_gamma: bm.rgb_gamma,
            invert_colormap: bm.invert_colormap,
            rgb_shoulder_enabled: should_enable_rgb_shoulder(bm.rgb_max, bm.rgb_input_is_srgb),
            ..CompositeUniformSpec::from_mode(&bm.mode, bm.rgb_input_is_srgb, opacity)
        },
    );

    PreparedBandMath {
        scissor: Some(layer_scissor),
        scenes,
        final_offset: Some(final_offset),
        use_rgba_present,
        colormap: bm.colormap,
    }
}

pub(super) fn record_scratch_passes<'a>(
    meshes: &'a OverlayMeshPool,
    palettes: &'a PaletteCache,
    encoder: &mut wgpu::CommandEncoder,
    prepared: &PreparedBandMath,
    bm: &'a DrawBandMathLayer,
    ctx: &ScratchPassCtx<'a>,
) -> bool {
    let Some(layer_scissor) = prepared.scissor else {
        return false;
    };
    if prepared.scenes.is_empty() {
        return false;
    }
    record_single_or_bake_rgba0_scenes(
        meshes,
        palettes,
        encoder,
        layer_scissor,
        &bm.epochs,
        bm.mode.required_bands(),
        &prepared.scenes,
        prepared.use_rgba_present,
        bm.colormap,
        "multi-scene band-math rgba0 bake pass",
        ctx,
    )
}

/// Typed fullscreen draw spec separating 3-group `band_math_composite.wgsl`
/// from 2-group `scratch_present.wgsl`.
pub(super) enum ScratchCompositeDrawSpec {
    BandMath {
        scissor: [u32; 4],
        composite_offset: u32,
        colormap: ColormapId,
        viewport: [u32; 2],
    },
    Present {
        scissor: [u32; 4],
        present_offset: u32,
        multiply_blend: bool,
        viewport: [u32; 2],
    },
}

fn record_band_math_fullscreen_draw<'a>(
    pass: &mut wgpu::RenderPass<'a>,
    pipeline: &'a wgpu::RenderPipeline,
    scissor: [u32; 4],
    scratch_bg: &'a wgpu::BindGroup,
    arena: &'a DynamicUniformArena,
    comp_offset: u32,
    palette_bg: &'a wgpu::BindGroup,
) {
    let [sx, sy, sw, sh] = scissor;
    pass.set_scissor_rect(sx, sy, sw, sh);
    pass.set_pipeline(pipeline);
    pass.set_bind_group(0, scratch_bg, &[]);
    pass.set_bind_group(
        1,
        arena.bind_group(UniformSlot::BandMathComposite),
        &[comp_offset],
    );
    pass.set_bind_group(2, palette_bg, &[]);
    pass.draw(0..3, 0..1);
}

pub(super) fn record_composite_draw<'a>(
    palettes: &'a PaletteCache,
    pass: &mut wgpu::RenderPass<'a>,
    spec: ScratchCompositeDrawSpec,
    ctx: &ScratchPassCtx<'a>,
) {
    match spec {
        ScratchCompositeDrawSpec::BandMath {
            scissor,
            composite_offset,
            colormap,
            viewport,
        } => {
            let Some(scratch_bg) = ctx.scratch.composite_bind_group() else {
                return;
            };
            let Some(palette_bg) = palettes.colormap_bind_group(colormap) else {
                return;
            };
            record_band_math_fullscreen_draw(
                pass,
                &ctx.pipelines.composite,
                scissor,
                scratch_bg,
                ctx.arena,
                composite_offset,
                palette_bg,
            );
            pass.set_scissor_rect(0, 0, viewport[0], viewport[1]);
        }
        ScratchCompositeDrawSpec::Present {
            scissor,
            present_offset,
            multiply_blend,
            viewport,
        } => {
            let Some(rgba_bg) = ctx.scratch.rgba_bind_group() else {
                return;
            };
            let pipeline = if multiply_blend {
                &ctx.pipelines.present_multiply
            } else {
                &ctx.pipelines.present_alpha
            };
            let [sx, sy, sw, sh] = scissor;
            pass.set_scissor_rect(sx, sy, sw, sh);
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, rgba_bg, &[]);
            pass.set_bind_group(
                1,
                ctx.arena.bind_group(UniformSlot::ScratchPresent),
                &[present_offset],
            );
            pass.draw(0..3, 0..1);
            pass.set_scissor_rect(0, 0, viewport[0], viewport[1]);
        }
    }
}
