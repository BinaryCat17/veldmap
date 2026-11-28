//! Dual-epoch scalar `TemporalDiff` and 0%-bleed-through RGB `TemporalCrossFade`
//! uniform preparation and scratch-target pass recording (non-overlapping Epoch A
//! scalar reduce and `Rgba8UnormSrgb` scratch bake).

use veldmap_core::glam::DVec3;
use veldmap_core::tile::PixelFormat;

use crate::band_math::clamp_rgb_gamma;
use crate::colormap::ColormapId;

use super::super::palette_cache::PaletteCache;
use super::super::scissor::compute_patch_sets_scissor_rect;
use super::super::scratch::QUIET_NAN_BITS;
use super::super::snapshot::{
    DrawDisplayEpoch, DrawTemporalCrossFadeLayer, DrawTemporalCrossFadeSource,
    DrawTemporalDiffLayer,
};
use super::super::swipe::ResolvedSwipe;
use super::super::uniforms::{
    BandMathCompositeUniform, BandMathReduceUniform, CompositeShaderMode, DynamicUniformArena,
    OverlayPatchUniform, UniformSlot,
};
use super::mesh::OverlayMeshPool;
use super::safe_inv_range;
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

fn push_display_epoch_uniforms(
    meshes: &OverlayMeshPool,
    arena: &mut DynamicUniformArena,
    eye: DVec3,
    epoch: &DrawDisplayEpoch,
) -> Vec<Option<u32>> {
    let mut offsets = Vec::with_capacity(epoch.patches.len());
    for patch in &epoch.patches {
        let off = meshes.peek(&patch.mesh_key).map(|mesh| {
            let offset_eye = (mesh.origin_ecef_m - eye).as_vec3().to_array();
            arena.push(&OverlayPatchUniform {
                offset_eye,
                // Outer layer opacity applies once during the final fullscreen
                // cross-fade composite so Epoch A/B scratch buffers stay full alpha.
                opacity: 1.0,
                uv_rect: patch.uv_rect,
            })
        });
        offsets.push(off);
    }
    offsets
}

struct RgbCompositeParams {
    mode: CompositeShaderMode,
    opacity: f32,
    rgb_min: [f32; 3],
    rgb_max: [f32; 3],
    rgb_gamma: f32,
    blend_t: f32,
    has_active_mask: bool,
    scl_mask_bits: u32,
}

fn push_rgb_composite_uniform(arena: &mut DynamicUniformArena, p: RgbCompositeParams) -> u32 {
    let (r_min, r_inv) = safe_inv_range(p.rgb_min[0], p.rgb_max[0]);
    let (g_min, g_inv) = safe_inv_range(p.rgb_min[1], p.rgb_max[1]);
    let (b_min, b_inv) = safe_inv_range(p.rgb_min[2], p.rgb_max[2]);
    let inv_gamma = 1.0 / clamp_rgb_gamma(p.rgb_gamma);
    arena.push(&BandMathCompositeUniform {
        opacity: p.opacity,
        mode: p.mode.as_u32(),
        stretch_min: 0.0,
        stretch_inv_range: 1.0,
        rgb_min: [r_min, g_min, b_min, inv_gamma],
        rgb_inv_range: [r_inv, g_inv, b_inv, p.blend_t.clamp(0.0, 1.0)],
        invert_colormap: 0,
        scl_mask_enabled: u32::from(p.has_active_mask),
        scl_mask_bits: p.scl_mask_bits,
        diff_slot: 0,
    })
}

pub(super) fn push_temporal_diff_uniforms(
    ctx: &BandMathUniformCtx<'_>,
    arena: &mut DynamicUniformArena,
    layer_id: u64,
    diff: &DrawTemporalDiffLayer,
    (use_mrt_a, use_mrt_b): (bool, bool),
    opacity: f32,
    swipe: Option<ResolvedSwipe>,
) -> PreparedTemporalDiff {
    let n = diff.required_input_bands();
    let ready = opacity > 0.001
        && diff.is_valid_scalar()
        && diff.epoch_a.bands.len() >= n
        && diff.epoch_b.bands.len() >= n;
    let projected = ready
        .then(|| {
            let sets = diff
                .epoch_a
                .active_warp_patch_sets_for(n, false, diff.scl_mask_enabled)
                .chain(
                    diff.epoch_b
                        .active_warp_patch_sets_for(n, false, diff.scl_mask_enabled),
                );
            compute_patch_sets_scissor_rect(&ctx.snapshot.camera, ctx.width, ctx.height, sets)
        })
        .flatten();
    let scissor = apply_swipe_scissor(projected, swipe, layer_id, ctx.width, ctx.height);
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

    let shader_mode = diff.shader_mode().as_u32();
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
        mode: shader_mode,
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
    let (stretch_min, stretch_inv_range) = safe_inv_range(diff.stretch_min, diff.stretch_max);
    let composite_offset = arena.push(&BandMathCompositeUniform {
        opacity,
        mode: shader_mode,
        stretch_min,
        stretch_inv_range,
        rgb_min: [0.0, 0.0, 0.0, 1.0],
        rgb_inv_range: [1.0, 1.0, 1.0, 0.0],
        invert_colormap: u32::from(diff.invert_colormap),
        scl_mask_enabled: u32::from(epoch_b.has_active_mask),
        scl_mask_bits: diff.scl_mask_bits,
        diff_slot: n as u32,
    });

    PreparedTemporalDiff {
        scissor,
        epoch_a,
        reduce_offset: Some(reduce_offset),
        epoch_b,
        composite_offset: Some(composite_offset),
        colormap: diff.colormap,
    }
}

pub(super) fn push_temporal_cross_fade_uniforms(
    ctx: &BandMathUniformCtx<'_>,
    arena: &mut DynamicUniformArena,
    layer_id: u64,
    cf: &DrawTemporalCrossFadeLayer,
    (use_mrt_a, use_mrt_b): (bool, bool),
    opacity: f32,
    swipe: Option<ResolvedSwipe>,
) -> PreparedTemporalCrossFade {
    let projected = if opacity <= 0.001 {
        None
    } else {
        match &cf.source {
            DrawTemporalCrossFadeSource::BandMathRgb {
                scl_mask_enabled,
                epoch_a,
                epoch_b,
                ..
            } => {
                let a_ready = epoch_a.bands.len() >= 3;
                let b_ready = epoch_b.bands.len() >= 3;
                if !a_ready && !b_ready {
                    None
                } else {
                    let sets_a = a_ready
                        .then(|| epoch_a.active_warp_patch_sets_for(3, false, *scl_mask_enabled))
                        .into_iter()
                        .flatten();
                    let sets_b = b_ready
                        .then(|| epoch_b.active_warp_patch_sets_for(3, false, *scl_mask_enabled))
                        .into_iter()
                        .flatten();
                    compute_patch_sets_scissor_rect(
                        &ctx.snapshot.camera,
                        ctx.width,
                        ctx.height,
                        sets_a.chain(sets_b),
                    )
                }
            }
            DrawTemporalCrossFadeSource::DirectDisplay { epoch_a, epoch_b } => {
                if epoch_a.patches.is_empty() && epoch_b.patches.is_empty() {
                    None
                } else {
                    compute_patch_sets_scissor_rect(
                        &ctx.snapshot.camera,
                        ctx.width,
                        ctx.height,
                        [epoch_a.warp_patch_set(), epoch_b.warp_patch_set()],
                    )
                }
            }
        }
    };
    let scissor = apply_swipe_scissor(projected, swipe, layer_id, ctx.width, ctx.height);
    if scissor.is_none() {
        return PreparedTemporalCrossFade {
            scissor: None,
            kind: None,
            composite_offset: None,
        };
    }

    let blend_t = if cf.blend_t.is_finite() {
        cf.blend_t.clamp(0.0, 1.0)
    } else {
        0.0
    };
    match &cf.source {
        DrawTemporalCrossFadeSource::BandMathRgb {
            rgb_min,
            rgb_max,
            rgb_gamma,
            scl_mask_enabled,
            scl_mask_bits,
            epoch_a,
            epoch_b,
        } => {
            let prep_a = if epoch_a.bands.len() >= 3 {
                push_band_epoch_uniforms(
                    ctx.meshes,
                    arena,
                    ctx.eye,
                    &epoch_a.bands[..3],
                    epoch_a.scl.as_ref(),
                    *scl_mask_enabled,
                    use_mrt_a,
                )
            } else {
                empty_prepared_epoch()
            };
            let bake_a_offset = push_rgb_composite_uniform(
                arena,
                RgbCompositeParams {
                    mode: CompositeShaderMode::RgbComposite,
                    opacity: 1.0,
                    rgb_min: *rgb_min,
                    rgb_max: *rgb_max,
                    rgb_gamma: *rgb_gamma,
                    blend_t: 0.0,
                    has_active_mask: prep_a.has_active_mask,
                    scl_mask_bits: *scl_mask_bits,
                },
            );
            let prep_b = if epoch_b.bands.len() >= 3 {
                push_band_epoch_uniforms(
                    ctx.meshes,
                    arena,
                    ctx.eye,
                    &epoch_b.bands[..3],
                    epoch_b.scl.as_ref(),
                    *scl_mask_enabled,
                    use_mrt_b,
                )
            } else {
                empty_prepared_epoch()
            };
            let composite_offset = push_rgb_composite_uniform(
                arena,
                RgbCompositeParams {
                    mode: CompositeShaderMode::BandMathRgbCrossFade,
                    opacity,
                    rgb_min: *rgb_min,
                    rgb_max: *rgb_max,
                    rgb_gamma: *rgb_gamma,
                    blend_t,
                    has_active_mask: prep_b.has_active_mask,
                    scl_mask_bits: *scl_mask_bits,
                },
            );
            PreparedTemporalCrossFade {
                scissor,
                kind: Some(PreparedCrossFadeKind::BandMathRgb {
                    epoch_a: prep_a,
                    bake_a_offset,
                    epoch_b: prep_b,
                }),
                composite_offset: Some(composite_offset),
            }
        }
        DrawTemporalCrossFadeSource::DirectDisplay { epoch_a, epoch_b } => {
            let epoch_a_offsets = push_display_epoch_uniforms(ctx.meshes, arena, ctx.eye, epoch_a);
            let epoch_b_offsets = push_display_epoch_uniforms(ctx.meshes, arena, ctx.eye, epoch_b);
            let composite_offset = push_rgb_composite_uniform(
                arena,
                RgbCompositeParams {
                    mode: CompositeShaderMode::DirectDisplayCrossFade,
                    opacity,
                    rgb_min: [0.0; 3],
                    rgb_max: [1.0; 3],
                    rgb_gamma: 1.0,
                    blend_t,
                    has_active_mask: false,
                    scl_mask_bits: 0,
                },
            );
            PreparedTemporalCrossFade {
                scissor,
                kind: Some(PreparedCrossFadeKind::DirectDisplay {
                    epoch_a_offsets,
                    epoch_b_offsets,
                }),
                composite_offset: Some(composite_offset),
            }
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
    if !diff.is_valid_scalar() {
        return false;
    }
    let n = diff.required_input_bands();
    let float_views = ctx.scratch.float_views();
    if diff.epoch_a.bands.len() < n || diff.epoch_b.bands.len() < n || float_views.len() <= n {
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
    let [sx, sy, sw, sh] = scissor;
    let rgba_views = ctx.scratch.rgba_views();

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
        ) => {
            if rgba_views.is_empty() || ctx.scratch.float_views().len() < 3 {
                return false;
            }
            let Some(scratch_bg) = ctx.scratch.composite_bind_group() else {
                return false;
            };
            let palette_bg = palettes.dummy_bind_group();

            // 1. Rasterize Epoch A and bake stretched RGB + mask into
            //    `rgba_scratch[0]` (`blend: None`), or leave `rgba_scratch[0]`
            //    transparent if Epoch A is not yet loaded.
            let baked_a = epoch_a.bands.len() >= 3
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
                    pass.set_scissor_rect(sx, sy, sw, sh);
                    pass.set_pipeline(&ctx.pipelines.composite_rgba_bake);
                    pass.set_bind_group(0, scratch_bg, &[]);
                    pass.set_bind_group(
                        1,
                        ctx.arena.bind_group(UniformSlot::BandMathComposite),
                        &[*bake_a_offset],
                    );
                    pass.set_bind_group(2, palette_bg, &[]);
                    // Bind immutable 1x1 dummy on @group(3) while writing rgba_views[0]!
                    pass.set_bind_group(3, ctx.scratch.dummy_rgba_bind_group(), &[]);
                    pass.draw(0..3, 0..1);
                }
            }

            // 2. Rasterize Epoch B into `scratch[0..3]` + `mask` (or quiet-NaN clear).
            let wrote_b = epoch_b.bands.len() >= 3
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
        (
            DrawTemporalCrossFadeSource::DirectDisplay { epoch_a, epoch_b },
            PreparedCrossFadeKind::DirectDisplay {
                epoch_a_offsets,
                epoch_b_offsets,
            },
        ) => {
            if rgba_views.len() < 2 {
                return false;
            }
            for (slot_idx, (epoch, offsets)) in [
                (epoch_a, epoch_a_offsets.as_slice()),
                (epoch_b, epoch_b_offsets.as_slice()),
            ]
            .into_iter()
            .enumerate()
            {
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
                if !epoch.patches.is_empty() {
                    pass.set_scissor_rect(sx, sy, sw, sh);
                    pass.set_pipeline(ctx.display_scratch);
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
        _ => false,
    }
}
