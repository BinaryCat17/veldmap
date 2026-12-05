//! Dual-epoch scalar `TemporalDiff` and 0%-bleed-through `TemporalCrossFade`
//! (Scalar, RGB, and DirectDisplay) uniform preparation and scratch-target pass
//! recording (non-overlapping Epoch A scalar reduce and unified
//! `Rgba8UnormSrgb` scratch bake → `scratch_present.wgsl`).

use veldmap_core::expr::CompiledBandExpr;

use crate::clamp_unit_ratio;
use crate::colormap::ColormapId;

use super::super::palette_cache::PaletteCache;
use super::super::snapshot::{
    DrawBandEpoch, DrawBandMathMode, DrawDisplayEpoch, DrawQaMaskConfig,
    DrawTemporalCrossFadeLayer, DrawTemporalCrossFadeSource, DrawTemporalDiffLayer, WarpPatchSet,
    active_band_cross_fade_patch_sets,
};
use super::super::uniforms::{
    BandMathCompositeMode, BandMathReduceUniform, DynamicUniformArena, ScratchPresentMode,
    UniformSlot,
};
use super::band_math::{
    CompositeUniformSpec, PreparedBandMathScene, bake_band_scenes_to_rgba_slot,
    push_present_uniform, push_present_uniform_with_matte, push_scene_bake_uniforms,
    push_scenes_composite_or_bake_uniforms, push_visible_band_scenes,
    record_single_or_bake_rgba0_scenes, should_enable_rgb_shoulder,
};
use super::dem_mosaic::record_display_scratch_slot;
use super::direct::push_display_patch_uniforms;
use super::mesh::OverlayMeshPool;
use super::scratch_epoch::{
    BandMathUniformCtx, PreparedBandEpoch, ScratchPassCtx, begin_color_only_pass,
    clear_float_scratch_to_nan, color_clear_attachment, color_load_attachment,
    record_band_epoch_scratch,
};

/// Prepared dynamic uniform offsets, per-scene scissor, and per-scene
/// `BandMathReduceUniform` offset for one Epoch A scene.
pub(super) struct PreparedReduceScene {
    pub(super) scene_idx: usize,
    pub(super) scissor: [u32; 4],
    pub(super) epoch: PreparedBandEpoch,
    pub(super) reduce_offset: u32,
}

/// Prepared dynamic uniform offsets and union scissor bounds `S_AB` for one
/// dual-epoch scalar `TemporalDiff` layer.
pub(super) struct PreparedTemporalDiff {
    pub(super) scissor: Option<[u32; 4]>,
    pub(super) epoch_a: Vec<PreparedReduceScene>,
    pub(super) epoch_b: Vec<PreparedBandMathScene>,
    pub(super) final_offset: Option<u32>,
    pub(super) use_rgba_present: bool,
    /// When `true` (multi-scene Epoch A with active QA), accumulates Epoch A
    /// in-footprint QA masking into `epoch_a_qa_matte` (`R8Unorm`) via
    /// `BlendOperation::Max` instead of the single-scene `-INFINITY` sentinel.
    pub(super) use_epoch_a_qa_matte: bool,
    pub(super) colormap: ColormapId,
}

/// Source-specific prepared offsets for a dual-epoch cross-fade layer.
pub(super) enum PreparedCrossFadeKind {
    BandMathScalar {
        epoch_a: Vec<PreparedBandMathScene>,
        epoch_b: Vec<PreparedBandMathScene>,
        band_count: usize,
        colormap: ColormapId,
    },
    BandMathRgb {
        epoch_a: Vec<PreparedBandMathScene>,
        epoch_b: Vec<PreparedBandMathScene>,
    },
    DirectDisplay {
        epoch_a_offsets: Vec<Vec<Option<u32>>>,
        epoch_b_offsets: Vec<Vec<Option<u32>>>,
    },
}

/// Prepared dynamic uniform offsets and union scissor bounds `S_AB` for one
/// dual-epoch RGB `TemporalCrossFade` layer (always presented via
/// `scratch_present.wgsl`).
pub(super) struct PreparedTemporalCrossFade {
    pub(super) scissor: Option<[u32; 4]>,
    pub(super) kind: Option<PreparedCrossFadeKind>,
    pub(super) present_offset: Option<u32>,
}

pub(super) fn push_temporal_diff_uniforms(
    ctx: &BandMathUniformCtx<'_>,
    arena: &mut DynamicUniformArena,
    layer_id: u64,
    diff: &DrawTemporalDiffLayer,
    (mrt_a, mrt_b): (&[bool], &[bool]),
    opacity: f32,
) -> PreparedTemporalDiff {
    let n = diff.required_input_bands();
    let Some(layer_scissor) = ctx.resolve_scissor(
        layer_id,
        opacity,
        diff.is_ready(),
        diff.active_warp_patch_sets(),
    ) else {
        return PreparedTemporalDiff {
            scissor: None,
            epoch_a: Vec::new(),
            epoch_b: Vec::new(),
            final_offset: None,
            use_rgba_present: false,
            use_epoch_a_qa_matte: false,
            colormap: diff.colormap,
        };
    };

    let ops = diff.expr.packed_ops_vec4();
    let consts = diff.expr.packed_consts_vec4();
    let op_len = diff.expr.op_len();

    /// Bit pattern of `-INFINITY` written into Epoch A's `R32Float` reduction
    /// target on single-scene Epoch A for in-footprint QA-masked pixels
    /// (zero extra VRAM fast path).
    const REDUCE_QA_MASKED_BITS: u32 = 0xFF80_0000;

    let scenes_a = push_visible_band_scenes(
        ctx,
        arena,
        layer_scissor,
        &diff.epoch_a,
        n,
        diff.qa_mask,
        mrt_a,
    );
    let single_scene_a = scenes_a.len() == 1;
    let use_epoch_a_qa_matte =
        scenes_a.len() > 1 && scenes_a.iter().any(|s| s.prepared.has_active_mask);
    let mut epoch_a = Vec::with_capacity(scenes_a.len());
    for scene in scenes_a {
        let reduce_offset = arena.push(&BandMathReduceUniform {
            ops,
            consts,
            op_len,
            mask_enabled: u32::from(scene.prepared.has_active_mask),
            qa_masked_bits: if single_scene_a && scene.prepared.has_active_mask {
                REDUCE_QA_MASKED_BITS
            } else {
                0
            },
            _pad1: 0,
        });
        epoch_a.push(PreparedReduceScene {
            scene_idx: scene.scene_idx,
            scissor: scene.scissor,
            epoch: scene.prepared,
            reduce_offset,
        });
    }

    let mut epoch_b = push_visible_band_scenes(
        ctx,
        arena,
        layer_scissor,
        &diff.epoch_b,
        n,
        diff.qa_mask,
        mrt_b,
    );
    if epoch_a.is_empty() || epoch_b.is_empty() {
        return PreparedTemporalDiff {
            scissor: None,
            epoch_a,
            epoch_b,
            final_offset: None,
            use_rgba_present: false,
            use_epoch_a_qa_matte: false,
            colormap: diff.colormap,
        };
    }

    let (final_offset, use_rgba_present) = push_scenes_composite_or_bake_uniforms(
        arena,
        &mut epoch_b,
        CompositeUniformSpec {
            stretch_min: diff.stretch_min,
            stretch_max: diff.stretch_max,
            invert_colormap: diff.invert_colormap,
            diff_slot: n as u32,
            diff_sign: diff.diff_sign,
            epoch_a_matte_enabled: use_epoch_a_qa_matte,
            ..CompositeUniformSpec::from_mode(&DrawBandMathMode::scalar(diff.expr), false, opacity)
        },
    );

    PreparedTemporalDiff {
        scissor: Some(layer_scissor),
        epoch_a,
        epoch_b,
        final_offset: Some(final_offset),
        use_rgba_present,
        use_epoch_a_qa_matte,
        colormap: diff.colormap,
    }
}

struct ScalarCrossFadeUniformInputs<'a> {
    expr: CompiledBandExpr,
    colormap: ColormapId,
    invert_colormap: bool,
    stretch_min: f32,
    stretch_max: f32,
    qa_mask: DrawQaMaskConfig,
    epoch_a: &'a [DrawBandEpoch],
    epoch_b: &'a [DrawBandEpoch],
    use_mrt: (&'a [bool], &'a [bool]),
    blend_t: f32,
    opacity: f32,
}

fn push_band_math_scalar_cross_fade_uniforms(
    ctx: &BandMathUniformCtx<'_>,
    arena: &mut DynamicUniformArena,
    scissor: [u32; 4],
    inputs: ScalarCrossFadeUniformInputs<'_>,
) -> PreparedTemporalCrossFade {
    let band_count = inputs.expr.required_bands();
    let scalar_bake_spec = CompositeUniformSpec {
        mode: BandMathCompositeMode::ScalarExprBake,
        stretch_min: inputs.stretch_min,
        stretch_max: inputs.stretch_max,
        invert_colormap: inputs.invert_colormap,
        ..CompositeUniformSpec::from_mode(&DrawBandMathMode::scalar(inputs.expr), false, 1.0)
    };
    let mut prep_a = push_visible_band_scenes(
        ctx,
        arena,
        scissor,
        inputs.epoch_a,
        band_count,
        inputs.qa_mask,
        inputs.use_mrt.0,
    );
    push_scene_bake_uniforms(arena, &mut prep_a, scalar_bake_spec);

    let mut prep_b = push_visible_band_scenes(
        ctx,
        arena,
        scissor,
        inputs.epoch_b,
        band_count,
        inputs.qa_mask,
        inputs.use_mrt.1,
    );
    push_scene_bake_uniforms(arena, &mut prep_b, scalar_bake_spec);

    let present_offset = push_present_uniform_with_matte(
        arena,
        ScratchPresentMode::RgbaCrossFade,
        inputs.opacity,
        inputs.blend_t,
        true,
    );
    PreparedTemporalCrossFade {
        scissor: Some(scissor),
        kind: Some(PreparedCrossFadeKind::BandMathScalar {
            epoch_a: prep_a,
            epoch_b: prep_b,
            band_count,
            colormap: inputs.colormap,
        }),
        present_offset: Some(present_offset),
    }
}

struct RgbCrossFadeUniformInputs<'a> {
    rgb_min: [f32; 3],
    rgb_max: [f32; 3],
    rgb_gamma: f32,
    rgb_input_is_srgb: bool,
    qa_mask: DrawQaMaskConfig,
    epoch_a: &'a [DrawBandEpoch],
    epoch_b: &'a [DrawBandEpoch],
    use_mrt: (&'a [bool], &'a [bool]),
    blend_t: f32,
    opacity: f32,
}

fn push_band_math_rgb_cross_fade_uniforms(
    ctx: &BandMathUniformCtx<'_>,
    arena: &mut DynamicUniformArena,
    scissor: [u32; 4],
    inputs: RgbCrossFadeUniformInputs<'_>,
) -> PreparedTemporalCrossFade {
    let rgb_bake_spec = CompositeUniformSpec {
        rgb_min: inputs.rgb_min,
        rgb_max: inputs.rgb_max,
        rgb_gamma: inputs.rgb_gamma,
        rgb_shoulder_enabled: should_enable_rgb_shoulder(inputs.rgb_max, inputs.rgb_input_is_srgb),
        ..CompositeUniformSpec::from_mode(&DrawBandMathMode::Rgb, inputs.rgb_input_is_srgb, 1.0)
    };
    let mut prep_a = push_visible_band_scenes(
        ctx,
        arena,
        scissor,
        inputs.epoch_a,
        3,
        inputs.qa_mask,
        inputs.use_mrt.0,
    );
    push_scene_bake_uniforms(arena, &mut prep_a, rgb_bake_spec);

    let mut prep_b = push_visible_band_scenes(
        ctx,
        arena,
        scissor,
        inputs.epoch_b,
        3,
        inputs.qa_mask,
        inputs.use_mrt.1,
    );
    push_scene_bake_uniforms(arena, &mut prep_b, rgb_bake_spec);

    let present_offset = push_present_uniform(
        arena,
        ScratchPresentMode::RgbaCrossFade,
        inputs.opacity,
        inputs.blend_t,
    );
    PreparedTemporalCrossFade {
        scissor: Some(scissor),
        kind: Some(PreparedCrossFadeKind::BandMathRgb {
            epoch_a: prep_a,
            epoch_b: prep_b,
        }),
        present_offset: Some(present_offset),
    }
}

fn push_direct_display_cross_fade_uniforms(
    ctx: &BandMathUniformCtx<'_>,
    arena: &mut DynamicUniformArena,
    scissor: [u32; 4],
    epoch_a: &[DrawDisplayEpoch],
    epoch_b: &[DrawDisplayEpoch],
    blend_t: f32,
    opacity: f32,
) -> PreparedTemporalCrossFade {
    let epoch_a_offsets = epoch_a
        .iter()
        .map(|s| push_display_patch_uniforms(ctx.meshes, arena, ctx.eye, &s.patches, 1.0))
        .collect();
    let epoch_b_offsets = epoch_b
        .iter()
        .map(|s| push_display_patch_uniforms(ctx.meshes, arena, ctx.eye, &s.patches, 1.0))
        .collect();
    let present_offset =
        push_present_uniform(arena, ScratchPresentMode::RgbaCrossFade, opacity, blend_t);
    PreparedTemporalCrossFade {
        scissor: Some(scissor),
        kind: Some(PreparedCrossFadeKind::DirectDisplay {
            epoch_a_offsets,
            epoch_b_offsets,
        }),
        present_offset: Some(present_offset),
    }
}

pub(super) fn push_temporal_cross_fade_uniforms(
    ctx: &BandMathUniformCtx<'_>,
    arena: &mut DynamicUniformArena,
    layer_id: u64,
    cf: &DrawTemporalCrossFadeLayer,
    use_mrt: (&[bool], &[bool]),
    opacity: f32,
) -> PreparedTemporalCrossFade {
    let scissor = match &cf.source {
        DrawTemporalCrossFadeSource::BandMathScalar {
            expr,
            qa_mask,
            epoch_a,
            epoch_b,
            ..
        } => {
            let n = expr.required_bands();
            let ready =
                epoch_a.iter().any(|e| e.has_bands(n)) || epoch_b.iter().any(|e| e.has_bands(n));
            ctx.resolve_scissor(
                layer_id,
                opacity,
                ready,
                active_band_cross_fade_patch_sets(epoch_a, epoch_b, n, qa_mask.enabled),
            )
        }
        DrawTemporalCrossFadeSource::BandMathRgb {
            qa_mask,
            epoch_a,
            epoch_b,
            ..
        } => {
            let ready =
                epoch_a.iter().any(|e| e.has_bands(3)) || epoch_b.iter().any(|e| e.has_bands(3));
            ctx.resolve_scissor(
                layer_id,
                opacity,
                ready,
                active_band_cross_fade_patch_sets(epoch_a, epoch_b, 3, qa_mask.enabled),
            )
        }
        DrawTemporalCrossFadeSource::DirectDisplay { epoch_a, epoch_b } => {
            let ready =
                epoch_a.iter().any(|e| !e.is_empty()) || epoch_b.iter().any(|e| !e.is_empty());
            ctx.resolve_scissor(
                layer_id,
                opacity,
                ready,
                epoch_a
                    .iter()
                    .chain(epoch_b.iter())
                    .filter(|e| !e.is_empty())
                    .map(WarpPatchSet::as_ref),
            )
        }
    };
    let Some(scissor) = scissor else {
        return PreparedTemporalCrossFade {
            scissor: None,
            kind: None,
            present_offset: None,
        };
    };

    let blend_t = clamp_unit_ratio(cf.blend_t);
    match &cf.source {
        DrawTemporalCrossFadeSource::BandMathScalar {
            expr,
            colormap,
            invert_colormap,
            stretch_min,
            stretch_max,
            qa_mask,
            epoch_a,
            epoch_b,
        } => push_band_math_scalar_cross_fade_uniforms(
            ctx,
            arena,
            scissor,
            ScalarCrossFadeUniformInputs {
                expr: **expr,
                colormap: *colormap,
                invert_colormap: *invert_colormap,
                stretch_min: *stretch_min,
                stretch_max: *stretch_max,
                qa_mask: *qa_mask,
                epoch_a,
                epoch_b,
                use_mrt,
                blend_t,
                opacity,
            },
        ),
        DrawTemporalCrossFadeSource::BandMathRgb {
            rgb_min,
            rgb_max,
            rgb_gamma,
            rgb_input_is_srgb,
            qa_mask,
            epoch_a,
            epoch_b,
        } => push_band_math_rgb_cross_fade_uniforms(
            ctx,
            arena,
            scissor,
            RgbCrossFadeUniformInputs {
                rgb_min: *rgb_min,
                rgb_max: *rgb_max,
                rgb_gamma: *rgb_gamma,
                rgb_input_is_srgb: *rgb_input_is_srgb,
                qa_mask: *qa_mask,
                epoch_a,
                epoch_b,
                use_mrt,
                blend_t,
                opacity,
            },
        ),
        DrawTemporalCrossFadeSource::DirectDisplay { epoch_a, epoch_b } => {
            push_direct_display_cross_fade_uniforms(
                ctx, arena, scissor, epoch_a, epoch_b, blend_t, opacity,
            )
        }
    }
}

/// Record the 3-step dual-epoch scalar diff scratch pipeline:
/// 1. Clear `scratch[N]` to quiet-NaN once strictly across the union scissor `S_AB`.
/// 2. For each ready Epoch A scene, rasterize (`b0..bN` + optional QA mask) and
///    reduce into `scratch[N]` with `LoadOp::Load` (`discard;` preserves earlier scenes).
/// 3. Rasterize Epoch B (single-scene directly into `scratch[0..N]` + mask, or
///    multi-scene baked back-to-front into `rgba_views[0]`).
pub(super) fn record_temporal_diff_scratch_passes<'a>(
    meshes: &'a OverlayMeshPool,
    palettes: &'a PaletteCache,
    encoder: &mut wgpu::CommandEncoder,
    prepared: &PreparedTemporalDiff,
    diff: &'a DrawTemporalDiffLayer,
    ctx: &ScratchPassCtx<'a>,
) -> bool {
    let Some(layer_scissor) = prepared.scissor else {
        return false;
    };
    if !diff.is_ready() || prepared.epoch_a.is_empty() || prepared.epoch_b.is_empty() {
        return false;
    }
    let n = diff.required_input_bands();
    let float_views = ctx.scratch.float_views();
    if float_views.len() <= n {
        return false;
    }
    let Some(reduce_bg) = ctx.scratch.reduce_bind_group(n) else {
        return false;
    };

    clear_float_scratch_to_nan(encoder, layer_scissor, &float_views[n..=n], ctx);
    let epoch_a_matte_view = if prepared.use_epoch_a_qa_matte {
        let Some(matte_view) = ctx.scratch.epoch_a_qa_matte_view() else {
            return false;
        };
        let attachments = [color_clear_attachment(matte_view, wgpu::Color::TRANSPARENT)];
        let _pass = begin_color_only_pass(
            encoder,
            "temporal-diff Epoch A R8Unorm QA matte clear",
            &attachments,
        );
        Some(matte_view)
    } else {
        None
    };

    for scene_a in &prepared.epoch_a {
        let Some(epoch_a) = diff
            .epoch_a
            .get(scene_a.scene_idx)
            .filter(|e| e.has_bands(n))
        else {
            continue;
        };
        if !record_band_epoch_scratch(
            meshes,
            encoder,
            scene_a.scissor,
            &epoch_a.bands[..n],
            epoch_a.qa.as_ref(),
            &scene_a.epoch,
            ctx,
        ) {
            continue;
        }
        let [sx, sy, sw, sh] = scene_a.scissor;
        {
            let attachments = [color_load_attachment(&float_views[n])];
            let mut pass = begin_color_only_pass(
                encoder,
                "temporal-diff Epoch A scalar reduce pass",
                &attachments,
            );
            pass.set_scissor_rect(sx, sy, sw, sh);
            pass.set_pipeline(&ctx.pipelines.reduce);
            pass.set_bind_group(0, reduce_bg, &[]);
            pass.set_bind_group(
                1,
                ctx.arena.bind_group(UniformSlot::BandMathReduce),
                &[scene_a.reduce_offset],
            );
            pass.draw(0..3, 0..1);
        }
        if scene_a.epoch.has_active_mask
            && let Some(matte_view) = epoch_a_matte_view
        {
            let attachments = [color_load_attachment(matte_view)];
            let mut pass = begin_color_only_pass(
                encoder,
                "temporal-diff Epoch A R8Unorm QA matte pass",
                &attachments,
            );
            pass.set_scissor_rect(sx, sy, sw, sh);
            pass.set_pipeline(&ctx.pipelines.reduce_qa_matte);
            pass.set_bind_group(0, reduce_bg, &[]);
            pass.set_bind_group(
                1,
                ctx.arena.bind_group(UniformSlot::BandMathReduce),
                &[scene_a.reduce_offset],
            );
            pass.draw(0..3, 0..1);
        }
    }

    record_single_or_bake_rgba0_scenes(
        meshes,
        palettes,
        encoder,
        layer_scissor,
        &diff.epoch_b,
        n,
        &prepared.epoch_b,
        prepared.use_rgba_present,
        diff.colormap,
        "temporal-diff multi-scene Epoch B rgba0 bake pass",
        ctx,
    )
}

fn record_band_math_cross_fade_scratch<'a>(
    meshes: &'a OverlayMeshPool,
    palette_bg: &'a wgpu::BindGroup,
    encoder: &mut wgpu::CommandEncoder,
    band_count: usize,
    epochs: (&'a [DrawBandEpoch], &'a [DrawBandEpoch]),
    prepared: (&[PreparedBandMathScene], &[PreparedBandMathScene]),
    ctx: &ScratchPassCtx<'a>,
) -> bool {
    if ctx.scratch.rgba_views().len() < 2 || ctx.scratch.float_views().len() < band_count {
        return false;
    }
    let (epochs_a, epochs_b) = epochs;
    let (prep_a, prep_b) = prepared;

    bake_band_scenes_to_rgba_slot(
        meshes,
        palette_bg,
        encoder,
        0,
        epochs_a,
        band_count,
        prep_a,
        "temporal-crossfade BandMath Epoch A bake",
        ctx,
    ) && bake_band_scenes_to_rgba_slot(
        meshes,
        palette_bg,
        encoder,
        1,
        epochs_b,
        band_count,
        prep_b,
        "temporal-crossfade BandMath Epoch B bake",
        ctx,
    )
}

type DisplayCrossFadeHalf<'a> = (&'a [DrawDisplayEpoch], &'a [Vec<Option<u32>>]);

fn record_direct_display_cross_fade_scratch<'a>(
    meshes: &'a OverlayMeshPool,
    encoder: &mut wgpu::CommandEncoder,
    scissor: [u32; 4],
    epochs: [DisplayCrossFadeHalf<'a>; 2],
    ctx: &ScratchPassCtx<'a>,
) -> bool {
    if ctx.scratch.rgba_views().len() < 2 {
        return false;
    }
    const LABELS: [&str; 2] = [
        "temporal-crossfade Direct Display Epoch A scratch",
        "temporal-crossfade Direct Display Epoch B scratch",
    ];
    for (slot_idx, (scenes, scene_offsets)) in epochs.into_iter().enumerate() {
        if !record_display_scratch_slot(
            meshes,
            encoder,
            slot_idx,
            scissor,
            scenes,
            scene_offsets,
            LABELS[slot_idx],
            ctx,
        ) {
            return false;
        }
    }
    true
}

/// Record the scratch passes for a 0%-bleed-through dual-epoch RGB cross-fade
/// (`BandMathRgb` or `DirectDisplay`, both baking Epoch A → `rgba_scratch[0]`
/// and Epoch B → `rgba_scratch[1]` for unified `scratch_present.wgsl` presentation).
pub(super) fn record_temporal_cross_fade_scratch_passes<'a>(
    meshes: &'a OverlayMeshPool,
    palettes: &'a PaletteCache,
    encoder: &mut wgpu::CommandEncoder,
    prepared: &PreparedTemporalCrossFade,
    cf: &'a DrawTemporalCrossFadeLayer,
    ctx: &ScratchPassCtx<'a>,
) -> bool {
    let (Some(scissor), Some(kind)) = (prepared.scissor, &prepared.kind) else {
        return false;
    };
    match (&cf.source, kind) {
        (
            DrawTemporalCrossFadeSource::BandMathScalar {
                epoch_a, epoch_b, ..
            },
            PreparedCrossFadeKind::BandMathScalar {
                epoch_a: prep_a,
                epoch_b: prep_b,
                band_count,
                colormap,
            },
        ) => {
            let Some(palette_bg) = palettes.colormap_bind_group(*colormap) else {
                return false;
            };
            record_band_math_cross_fade_scratch(
                meshes,
                palette_bg,
                encoder,
                *band_count,
                (epoch_a, epoch_b),
                (prep_a, prep_b),
                ctx,
            )
        }
        (
            DrawTemporalCrossFadeSource::BandMathRgb {
                epoch_a, epoch_b, ..
            },
            PreparedCrossFadeKind::BandMathRgb {
                epoch_a: prep_a,
                epoch_b: prep_b,
            },
        ) => record_band_math_cross_fade_scratch(
            meshes,
            palettes.dummy_bind_group(),
            encoder,
            3,
            (epoch_a, epoch_b),
            (prep_a, prep_b),
            ctx,
        ),
        (
            DrawTemporalCrossFadeSource::DirectDisplay { epoch_a, epoch_b },
            PreparedCrossFadeKind::DirectDisplay {
                epoch_a_offsets,
                epoch_b_offsets,
            },
        ) => record_direct_display_cross_fade_scratch(
            meshes,
            encoder,
            scissor,
            [(epoch_a, epoch_a_offsets), (epoch_b, epoch_b_offsets)],
            ctx,
        ),
        _ => false,
    }
}
