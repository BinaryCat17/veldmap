//! Dual-epoch scalar `TemporalDiff` and 0%-bleed-through RGB `TemporalCrossFade`
//! uniform preparation and scratch-target pass recording (non-overlapping Epoch A
//! scalar reduce and `Rgba8UnormSrgb` scratch bake).

use veldmap_core::tile::PixelFormat;

use crate::clamp_unit_ratio;
use crate::colormap::ColormapId;

use super::super::palette_cache::PaletteCache;
use super::super::scissor::compute_patch_sets_scissor_rect;
use super::super::scratch::QUIET_NAN_BITS;
use super::super::snapshot::{
    DrawBandEpoch, DrawDisplayEpoch, DrawTemporalCrossFadeLayer, DrawTemporalCrossFadeSource,
    DrawTemporalDiffLayer, active_rgb_cross_fade_patch_sets,
};
use super::super::uniforms::{
    BandMathReduceUniform, CompositeShaderMode, DynamicUniformArena, UniformSlot,
};
use super::band_math::{
    CompositeFullscreenDraw, CompositeUniformSpec, push_composite_uniform,
    record_composite_fullscreen_draw,
};
use super::direct::push_display_patch_uniforms;
use super::mesh::OverlayMeshPool;
use super::scratch_epoch::{
    BandMathPassCtx, BandMathUniformCtx, PreparedBandEpoch, apply_swipe_scissor,
    begin_color_only_pass, clear_float_scratch_to_nan, color_clear_attachment,
    empty_prepared_epoch, push_band_epoch_uniforms, record_band_epoch_scratch,
    record_scratch_single_patches,
};

/// Prepared dynamic uniform offsets and union scissor bounds `S_AB` for one
/// dual-epoch scalar `TemporalDiff` layer.
pub(super) struct PreparedTemporalDiff {
    pub(super) scissor: Option<[u32; 4]>,
    pub(super) epoch_a: PreparedBandEpoch,
    pub(super) reduce_offset: Option<u32>,
    pub(super) epoch_b: PreparedBandEpoch,
    pub(super) composite_offset: Option<u32>,
    pub(super) colormap: ColormapId,
}

/// Source-specific prepared offsets for a dual-epoch RGB cross-fade layer.
pub(super) enum PreparedCrossFadeKind {
    BandMathRgb {
        epoch_a: PreparedBandEpoch,
        bake_a_offset: u32,
        epoch_b: PreparedBandEpoch,
    },
    DirectDisplay {
        epoch_a_offsets: Vec<Option<u32>>,
        epoch_b_offsets: Vec<Option<u32>>,
    },
}

/// Prepared dynamic uniform offsets and union scissor bounds `S_AB` for one
/// dual-epoch RGB `TemporalCrossFade` layer.
pub(super) struct PreparedTemporalCrossFade {
    pub(super) scissor: Option<[u32; 4]>,
    pub(super) kind: Option<PreparedCrossFadeKind>,
    pub(super) composite_offset: Option<u32>,
}

pub(super) fn push_temporal_diff_uniforms(
    ctx: &BandMathUniformCtx<'_>,
    arena: &mut DynamicUniformArena,
    layer_id: u64,
    diff: &DrawTemporalDiffLayer,
    (use_mrt_a, use_mrt_b): (bool, bool),
    opacity: f32,
) -> PreparedTemporalDiff {
    let n = diff.required_input_bands();
    let projected = (opacity > 0.001 && diff.is_ready())
        .then(|| {
            compute_patch_sets_scissor_rect(
                &ctx.snapshot.camera,
                ctx.width,
                ctx.height,
                diff.active_warp_patch_sets(false, false),
            )
        })
        .flatten();
    let scissor = apply_swipe_scissor(projected, ctx.swipe, layer_id, ctx.width, ctx.height);
    if scissor.is_none() {
        return PreparedTemporalDiff {
            scissor: None,
            epoch_a: empty_prepared_epoch(),
            reduce_offset: None,
            epoch_b: empty_prepared_epoch(),
            composite_offset: None,
            colormap: diff.colormap,
        };
    }

    let mode = diff.shader_mode();
    let epoch_a = push_band_epoch_uniforms(
        ctx.meshes,
        arena,
        ctx.eye,
        &diff.epoch_a.bands[..n],
        diff.epoch_a.scl.as_ref(),
        diff.scl_mask_enabled,
        use_mrt_a,
    );
    let reduce_offset = arena.push(&BandMathReduceUniform {
        mode: mode.as_u32(),
        scl_mask_enabled: u32::from(epoch_a.has_active_mask),
        scl_mask_bits: diff.scl_mask_bits,
        nan_bits: QUIET_NAN_BITS,
    });
    let epoch_b = push_band_epoch_uniforms(
        ctx.meshes,
        arena,
        ctx.eye,
        &diff.epoch_b.bands[..n],
        diff.epoch_b.scl.as_ref(),
        diff.scl_mask_enabled,
        use_mrt_b,
    );
    let composite_offset = push_composite_uniform(
        arena,
        CompositeUniformSpec {
            stretch_min: diff.stretch_min,
            stretch_max: diff.stretch_max,
            invert_colormap: diff.invert_colormap,
            has_active_mask: epoch_b.has_active_mask,
            scl_mask_bits: diff.scl_mask_bits,
            diff_slot: n as u32,
            ..CompositeUniformSpec::new(mode, opacity)
        },
    );

    PreparedTemporalDiff {
        scissor,
        epoch_a,
        reduce_offset: Some(reduce_offset),
        epoch_b,
        composite_offset: Some(composite_offset),
        colormap: diff.colormap,
    }
}

fn cross_fade_projected_scissor(
    ctx: &BandMathUniformCtx<'_>,
    source: &DrawTemporalCrossFadeSource,
    opacity: f32,
) -> Option<[u32; 4]> {
    if opacity <= 0.001 {
        return None;
    }
    match source {
        DrawTemporalCrossFadeSource::BandMathRgb {
            scl_mask_enabled,
            epoch_a,
            epoch_b,
            ..
        } => {
            if !epoch_a.has_bands(3) && !epoch_b.has_bands(3) {
                return None;
            }
            compute_patch_sets_scissor_rect(
                &ctx.snapshot.camera,
                ctx.width,
                ctx.height,
                active_rgb_cross_fade_patch_sets(epoch_a, epoch_b, *scl_mask_enabled, false, false),
            )
        }
        DrawTemporalCrossFadeSource::DirectDisplay { epoch_a, epoch_b } => {
            if epoch_a.is_empty() && epoch_b.is_empty() {
                return None;
            }
            compute_patch_sets_scissor_rect(
                &ctx.snapshot.camera,
                ctx.width,
                ctx.height,
                [epoch_a.as_ref(), epoch_b.as_ref()],
            )
        }
    }
}

struct RgbCrossFadeUniformInputs<'a> {
    rgb_min: [f32; 3],
    rgb_max: [f32; 3],
    rgb_gamma: f32,
    scl_mask_enabled: bool,
    scl_mask_bits: u32,
    epoch_a: &'a DrawBandEpoch,
    epoch_b: &'a DrawBandEpoch,
    use_mrt: (bool, bool),
    blend_t: f32,
    opacity: f32,
}

fn push_band_math_rgb_cross_fade_uniforms(
    ctx: &BandMathUniformCtx<'_>,
    arena: &mut DynamicUniformArena,
    scissor: [u32; 4],
    inputs: RgbCrossFadeUniformInputs<'_>,
) -> PreparedTemporalCrossFade {
    let push_epoch = |arena: &mut DynamicUniformArena, epoch: &DrawBandEpoch, use_mrt: bool| {
        if epoch.has_bands(3) {
            push_band_epoch_uniforms(
                ctx.meshes,
                arena,
                ctx.eye,
                &epoch.bands[..3],
                epoch.scl.as_ref(),
                inputs.scl_mask_enabled,
                use_mrt,
            )
        } else {
            empty_prepared_epoch()
        }
    };
    let prep_a = push_epoch(arena, inputs.epoch_a, inputs.use_mrt.0);
    let bake_a_offset = push_composite_uniform(
        arena,
        CompositeUniformSpec {
            rgb_min: inputs.rgb_min,
            rgb_max: inputs.rgb_max,
            rgb_gamma: inputs.rgb_gamma,
            has_active_mask: prep_a.has_active_mask,
            scl_mask_bits: inputs.scl_mask_bits,
            ..CompositeUniformSpec::new(CompositeShaderMode::RgbComposite, 1.0)
        },
    );
    let prep_b = push_epoch(arena, inputs.epoch_b, inputs.use_mrt.1);
    let composite_offset = push_composite_uniform(
        arena,
        CompositeUniformSpec {
            rgb_min: inputs.rgb_min,
            rgb_max: inputs.rgb_max,
            rgb_gamma: inputs.rgb_gamma,
            blend_t: inputs.blend_t,
            has_active_mask: prep_b.has_active_mask,
            scl_mask_bits: inputs.scl_mask_bits,
            ..CompositeUniformSpec::new(CompositeShaderMode::BandMathRgbCrossFade, inputs.opacity)
        },
    );
    PreparedTemporalCrossFade {
        scissor: Some(scissor),
        kind: Some(PreparedCrossFadeKind::BandMathRgb {
            epoch_a: prep_a,
            bake_a_offset,
            epoch_b: prep_b,
        }),
        composite_offset: Some(composite_offset),
    }
}

fn push_direct_display_cross_fade_uniforms(
    ctx: &BandMathUniformCtx<'_>,
    arena: &mut DynamicUniformArena,
    scissor: [u32; 4],
    epoch_a: &DrawDisplayEpoch,
    epoch_b: &DrawDisplayEpoch,
    blend_t: f32,
    opacity: f32,
) -> PreparedTemporalCrossFade {
    // Outer layer opacity applies once during the final fullscreen cross-fade
    // composite so Epoch A/B scratch buffers stay full alpha.
    let epoch_a_offsets =
        push_display_patch_uniforms(ctx.meshes, arena, ctx.eye, &epoch_a.patches, 1.0);
    let epoch_b_offsets =
        push_display_patch_uniforms(ctx.meshes, arena, ctx.eye, &epoch_b.patches, 1.0);
    let composite_offset = push_composite_uniform(
        arena,
        CompositeUniformSpec {
            blend_t,
            ..CompositeUniformSpec::new(CompositeShaderMode::DirectDisplayCrossFade, opacity)
        },
    );
    PreparedTemporalCrossFade {
        scissor: Some(scissor),
        kind: Some(PreparedCrossFadeKind::DirectDisplay {
            epoch_a_offsets,
            epoch_b_offsets,
        }),
        composite_offset: Some(composite_offset),
    }
}

pub(super) fn push_temporal_cross_fade_uniforms(
    ctx: &BandMathUniformCtx<'_>,
    arena: &mut DynamicUniformArena,
    layer_id: u64,
    cf: &DrawTemporalCrossFadeLayer,
    use_mrt: (bool, bool),
    opacity: f32,
) -> PreparedTemporalCrossFade {
    let projected = cross_fade_projected_scissor(ctx, &cf.source, opacity);
    let Some(scissor) = apply_swipe_scissor(projected, ctx.swipe, layer_id, ctx.width, ctx.height)
    else {
        return PreparedTemporalCrossFade {
            scissor: None,
            kind: None,
            composite_offset: None,
        };
    };

    let blend_t = clamp_unit_ratio(cf.blend_t);
    match &cf.source {
        DrawTemporalCrossFadeSource::BandMathRgb {
            rgb_min,
            rgb_max,
            rgb_gamma,
            scl_mask_enabled,
            scl_mask_bits,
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
                scl_mask_enabled: *scl_mask_enabled,
                scl_mask_bits: *scl_mask_bits,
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
/// 1. Rasterize Epoch A (`b0..bN` -> `scratch[0..N]`, `SCL_A` -> `mask`).
/// 2. Reduce Epoch A via the non-overlapping read-only `reduce_bind_group(N)`
///    into `scratch[N]` (baking masked/uncovered pixels to quiet-NaN).
/// 3. Rasterize Epoch B (`b0..bN` -> `scratch[0..N]`, `SCL_B` -> `mask`,
///    leaving `scratch[N]` intact).
pub(super) fn record_temporal_diff_scratch_passes<'a>(
    meshes: &'a OverlayMeshPool,
    encoder: &mut wgpu::CommandEncoder,
    prepared: &PreparedTemporalDiff,
    diff: &'a DrawTemporalDiffLayer,
    ctx: &BandMathPassCtx<'a>,
) -> bool {
    let (Some(scissor), Some(reduce_offset)) = (prepared.scissor, prepared.reduce_offset) else {
        return false;
    };
    if !diff.is_ready() {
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

    // 1. Rasterize Epoch A into `scratch[0..N]` + `mask`.
    if !record_band_epoch_scratch(
        meshes,
        encoder,
        scissor,
        &diff.epoch_a.bands[..n],
        diff.epoch_a.scl.as_ref(),
        &prepared.epoch_a,
        ctx,
    ) {
        return false;
    }

    // 2. Reduce Epoch A from non-overlapping `reduce_bg` into `scratch[N]`.
    {
        let [sx, sy, sw, sh] = scissor;
        let attachments = [color_clear_attachment(
            &float_views[n],
            wgpu::Color::TRANSPARENT,
        )];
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
            &[reduce_offset],
        );
        pass.draw(0..3, 0..1);
    }

    // 3. Rasterize Epoch B into `scratch[0..N]` + `mask` (leaving `scratch[N]` intact).
    record_band_epoch_scratch(
        meshes,
        encoder,
        scissor,
        &diff.epoch_b.bands[..n],
        diff.epoch_b.scl.as_ref(),
        &prepared.epoch_b,
        ctx,
    )
}

fn record_band_math_rgb_cross_fade_scratch<'a>(
    meshes: &'a OverlayMeshPool,
    palettes: &'a PaletteCache,
    encoder: &mut wgpu::CommandEncoder,
    scissor: [u32; 4],
    epochs: (&'a DrawBandEpoch, &'a DrawBandEpoch),
    prepared: (&PreparedBandEpoch, u32, &PreparedBandEpoch),
    ctx: &BandMathPassCtx<'a>,
) -> bool {
    let rgba_views = ctx.scratch.rgba_views();
    if rgba_views.is_empty() || ctx.scratch.float_views().len() < 3 {
        return false;
    }
    let Some(scratch_bg) = ctx.scratch.composite_bind_group() else {
        return false;
    };
    let (epoch_a, epoch_b) = epochs;
    let (prep_a, bake_a_offset, prep_b) = prepared;
    let palette_bg = palettes.dummy_bind_group();

    // 1. Rasterize Epoch A and bake stretched RGB + mask into
    //    `rgba_scratch[0]` (`blend: None`), or leave `rgba_scratch[0]`
    //    transparent if Epoch A is not yet loaded.
    let baked_a = epoch_a.has_bands(3)
        && record_band_epoch_scratch(
            meshes,
            encoder,
            scissor,
            &epoch_a.bands[..3],
            epoch_a.scl.as_ref(),
            prep_a,
            ctx,
        );
    {
        let attachments = [color_clear_attachment(
            &rgba_views[0],
            wgpu::Color::TRANSPARENT,
        )];
        let mut pass = begin_color_only_pass(
            encoder,
            "temporal-crossfade BandMath RGB Epoch A bake",
            &attachments,
        );
        if baked_a {
            // Bind immutable 1x1 dummy on @group(3) while writing rgba_views[0]!
            record_composite_fullscreen_draw(
                &mut pass,
                CompositeFullscreenDraw {
                    pipeline: &ctx.pipelines.composite_rgba_bake,
                    scissor,
                    scratch_bg,
                    arena: ctx.arena,
                    comp_offset: bake_a_offset,
                    palette_bg,
                    rgba_bg: ctx.scratch.dummy_rgba_bind_group(),
                },
            );
        }
    }

    // 2. Rasterize Epoch B into `scratch[0..3]` + `mask` (or quiet-NaN clear).
    let wrote_b = epoch_b.has_bands(3)
        && record_band_epoch_scratch(
            meshes,
            encoder,
            scissor,
            &epoch_b.bands[..3],
            epoch_b.scl.as_ref(),
            prep_b,
            ctx,
        );
    if !wrote_b {
        clear_float_scratch_to_nan(encoder, scissor, 3, ctx);
    }
    true
}

fn record_direct_display_cross_fade_scratch<'a>(
    meshes: &'a OverlayMeshPool,
    encoder: &mut wgpu::CommandEncoder,
    scissor: [u32; 4],
    epochs: [(&'a DrawDisplayEpoch, &[Option<u32>]); 2],
    ctx: &BandMathPassCtx<'a>,
) -> bool {
    let rgba_views = ctx.scratch.rgba_views();
    if rgba_views.len() < 2 {
        return false;
    }
    let [sx, sy, sw, sh] = scissor;
    for (slot_idx, (epoch, offsets)) in epochs.into_iter().enumerate() {
        let attachments = [color_clear_attachment(
            &rgba_views[slot_idx],
            wgpu::Color::TRANSPARENT,
        )];
        let mut pass = begin_color_only_pass(
            encoder,
            if slot_idx == 0 {
                "temporal-crossfade Direct Display Epoch A scratch"
            } else {
                "temporal-crossfade Direct Display Epoch B scratch"
            },
            &attachments,
        );
        if !epoch.is_empty() {
            pass.set_scissor_rect(sx, sy, sw, sh);
            pass.set_pipeline(&ctx.pipelines.display_scratch);
            pass.set_bind_group(0, ctx.camera_bg, &[]);
            record_scratch_single_patches(
                meshes,
                &mut pass,
                &epoch.patches,
                offsets,
                ctx.arena,
                UniformSlot::Overlay,
                |t| ctx.bind_groups.get(t, PixelFormat::Rgba8UnormSrgb),
            );
        }
    }
    true
}

/// Record the scratch passes for a 0%-bleed-through dual-epoch RGB cross-fade:
/// - `BandMathRgb`: rasterize Epoch A -> bake into `rgba_scratch[0]` (`blend: None`,
///   binding `dummy_rgba_bind_group` on `@group(3)` so zero read/write hazard)
///   -> rasterize Epoch B into `scratch[0..3]` + `mask`.
/// - `DirectDisplay`: rasterize Epoch A into `rgba_scratch[0]` and Epoch B into
///   `rgba_scratch[1]` (`blend: None`, `8 B/px`, zero `R32Float`).
pub(super) fn record_temporal_cross_fade_scratch_passes<'a>(
    meshes: &'a OverlayMeshPool,
    palettes: &'a PaletteCache,
    encoder: &mut wgpu::CommandEncoder,
    prepared: &PreparedTemporalCrossFade,
    cf: &'a DrawTemporalCrossFadeLayer,
    ctx: &BandMathPassCtx<'a>,
) -> bool {
    let (Some(scissor), Some(kind)) = (prepared.scissor, &prepared.kind) else {
        return false;
    };

    match (&cf.source, kind) {
        (
            DrawTemporalCrossFadeSource::BandMathRgb {
                epoch_a, epoch_b, ..
            },
            PreparedCrossFadeKind::BandMathRgb {
                epoch_a: prep_a,
                bake_a_offset,
                epoch_b: prep_b,
            },
        ) => record_band_math_rgb_cross_fade_scratch(
            meshes,
            palettes,
            encoder,
            scissor,
            (epoch_a, epoch_b),
            (prep_a, *bake_a_offset, prep_b),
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
            [
                (epoch_a, epoch_a_offsets.as_slice()),
                (epoch_b, epoch_b_offsets.as_slice()),
            ],
            ctx,
        ),
        _ => false,
    }
}
