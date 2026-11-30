//! Single-epoch multi-asset screen-space `BandMath` uniform preparation,
//! scratch-pass dispatch, shared [`BandMathCompositeUniform`] packing, and
//! scissored fullscreen composite recording.

use crate::band_math::clamp_rgb_gamma;
use crate::colormap::ColormapId;

use super::super::palette_cache::PaletteCache;
use super::super::snapshot::{DrawBandEpoch, DrawBandMathLayer};
use super::super::uniforms::{
    BandMathCompositeUniform, CompositeShaderMode, DynamicUniformArena, UniformSlot,
};
use super::mesh::OverlayMeshPool;
use super::safe_inv_range;
use super::scratch_epoch::{
    BandMathPassCtx, BandMathUniformCtx, PreparedBandEpoch, begin_color_only_pass,
    color_clear_attachment, color_load_attachment, push_band_epoch_uniforms,
    record_band_epoch_scratch,
};

/// Shared inputs for packing and pushing one [`BandMathCompositeUniform`]
/// across single-epoch `BandMath`, dual-epoch `TemporalDiff`, and RGB
/// `TemporalCrossFade` (both Epoch A bake and final composite).
#[derive(Clone, Copy)]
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

/// Prepared dynamic uniform offsets, per-scene projected AABB scissor, and
/// optional per-scene `Rgba8UnormSrgb` bake uniform offset for one scene inside
/// a multi-scene `BandMath`, `TemporalDiff` Epoch B, or `BandMathRgb` pass.
pub(super) struct PreparedBandMathScene {
    pub(super) scene_idx: usize,
    pub(super) scissor: [u32; 4],
    pub(super) prepared: PreparedBandEpoch,
    pub(super) bake_composite_offset: Option<u32>,
}

/// Prepared dynamic uniform offsets and clamped scissor bounds for one
/// `BandMath` layer (single-scene direct composite or multi-scene `rgba_views[0]`
/// clear-once + `LoadOp::Load` bake + single `Rgba0Passthrough` composite).
pub(super) struct PreparedBandMath {
    pub(super) scissor: Option<[u32; 4]>,
    pub(super) scenes: Vec<PreparedBandMathScene>,
    pub(super) composite_offset: Option<u32>,
    pub(super) use_rgba_scratch: bool,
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
    scl_mask_enabled: bool,
    mrt_flags: &[bool],
) -> Vec<PreparedBandMathScene> {
    let mut scenes = Vec::new();
    for (scene_idx, epoch) in epochs.iter().enumerate() {
        if !epoch.has_bands(band_count) {
            continue;
        }
        let Some(scene_scissor) = ctx.resolve_scene_scissor(
            layer_scissor,
            epoch.active_warp_patch_sets_for(band_count, scl_mask_enabled),
        ) else {
            continue;
        };
        let use_mrt = mrt_flags.get(scene_idx).copied().unwrap_or(false);
        let prepared = push_band_epoch_uniforms(
            ctx.meshes,
            arena,
            ctx.eye,
            &epoch.bands[..band_count],
            epoch.scl.as_ref(),
            scl_mask_enabled,
            use_mrt,
        );
        scenes.push(PreparedBandMathScene {
            scene_idx,
            scissor: scene_scissor,
            prepared,
            bake_composite_offset: None,
        });
    }
    scenes
}

/// Push a per-scene bake [`BandMathCompositeUniform`] (populating each scene's
/// own `has_active_mask` so mixed SCL / non-SCL scenes never bleed stale mask
/// pixels) into `arena` and store its dynamic offset in
/// `scene.bake_composite_offset`.
pub(super) fn push_scene_bake_uniforms(
    arena: &mut DynamicUniformArena,
    scenes: &mut [PreparedBandMathScene],
    bake_spec: CompositeUniformSpec,
) {
    for scene in scenes {
        let bake_offset = push_composite_uniform(
            arena,
            CompositeUniformSpec {
                has_active_mask: scene.prepared.has_active_mask,
                ..bake_spec
            },
        );
        scene.bake_composite_offset = Some(bake_offset);
    }
}

/// Push composite uniform(s) for a non-empty `scenes` list:
/// - `scenes.len() == 1`: single-scene direct composite using `base_spec` with
///   `scenes[0]`'s `has_active_mask` (returns `(composite_offset, false)`).
/// - `scenes.len() > 1`: per-scene full-alpha (`opacity = 1.0`) bake uniforms
///   stored in `scene.bake_composite_offset` plus one outer
///   `Rgba0Passthrough(base_spec.opacity)` composite applying layer opacity
///   strictly once (returns `(composite_offset, true)`).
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

    push_scene_bake_uniforms(
        arena,
        scenes,
        CompositeUniformSpec {
            opacity: 1.0,
            ..base_spec
        },
    );
    let composite_offset = push_composite_uniform(
        arena,
        CompositeUniformSpec::new(CompositeShaderMode::Rgba0Passthrough, base_spec.opacity),
    );
    (composite_offset, true)
}

/// Clear `rgba_views[target_slot]` once to transparent and bake each scene in
/// `scenes` back-to-front via `LoadOp::Load` + `composite_rgba_bake`
/// (`blend: None`, binding `dummy_rgba_bind_group` on `@group(3)` so there is
/// zero read/write hazard and fragment `discard;` preserves earlier valid
/// scenes).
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
    ctx: &BandMathPassCtx<'a>,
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
            epoch.scl.as_ref(),
            &scene.prepared,
            ctx,
        ) {
            continue;
        }
        let attachments = [color_load_attachment(target_view)];
        let mut pass = begin_color_only_pass(encoder, pass_label, &attachments);
        // Bind immutable 1x1 dummy on @group(3) while writing `rgba_views[target_slot]`.
        record_composite_fullscreen_draw(
            &mut pass,
            CompositeFullscreenDraw {
                pipeline: &ctx.pipelines.composite_rgba_bake,
                scissor: scene.scissor,
                scratch_bg,
                arena: ctx.arena,
                comp_offset: bake_offset,
                palette_bg,
                rgba_bg: ctx.scratch.dummy_rgba_bind_group(),
            },
        );
    }
    true
}

/// Record either a single-scene direct float+mask scratch pass across
/// `layer_scissor` (`!use_rgba_scratch`) or a multi-scene back-to-front bake
/// into `rgba_views[0]` (`use_rgba_scratch`).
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
    use_rgba_scratch: bool,
    colormap: ColormapId,
    bake_pass_label: &'static str,
    ctx: &BandMathPassCtx<'a>,
) -> bool {
    if !use_rgba_scratch {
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
            epoch.scl.as_ref(),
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
            composite_offset: None,
            use_rgba_scratch: false,
            colormap: bm.colormap,
        };
    };

    let n = bm.formula.required_bands();
    let mut scenes = push_visible_band_scenes(
        ctx,
        arena,
        layer_scissor,
        &bm.epochs,
        n,
        bm.scl_mask_enabled,
        mrt_flags,
    );
    if scenes.is_empty() {
        return PreparedBandMath {
            scissor: None,
            scenes,
            composite_offset: None,
            use_rgba_scratch: false,
            colormap: bm.colormap,
        };
    }

    let mode = CompositeShaderMode::from_formula(bm.formula);
    let (composite_offset, use_rgba_scratch) = push_scenes_composite_or_bake_uniforms(
        arena,
        &mut scenes,
        CompositeUniformSpec {
            stretch_min: bm.stretch_min,
            stretch_max: bm.stretch_max,
            rgb_min: bm.rgb_min,
            rgb_max: bm.rgb_max,
            rgb_gamma: bm.rgb_gamma,
            invert_colormap: bm.invert_colormap,
            scl_mask_bits: bm.scl_mask_bits,
            ..CompositeUniformSpec::new(mode, opacity)
        },
    );

    PreparedBandMath {
        scissor: Some(layer_scissor),
        scenes,
        composite_offset: Some(composite_offset),
        use_rgba_scratch,
        colormap: bm.colormap,
    }
}

pub(super) fn record_scratch_passes<'a>(
    meshes: &'a OverlayMeshPool,
    palettes: &'a PaletteCache,
    encoder: &mut wgpu::CommandEncoder,
    prepared: &PreparedBandMath,
    bm: &'a DrawBandMathLayer,
    ctx: &BandMathPassCtx<'a>,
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
        bm.formula.required_bands(),
        &prepared.scenes,
        prepared.use_rgba_scratch,
        bm.colormap,
        "multi-scene band-math rgba0 bake pass",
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
