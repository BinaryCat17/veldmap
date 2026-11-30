//! Dual-epoch scalar `TemporalDiff` and 0%-bleed-through RGB `TemporalCrossFade`
//! uniform preparation and scratch-target pass recording (non-overlapping Epoch A
//! scalar reduce and multi-scene `Rgba8UnormSrgb` scratch bake).

use veldmap_core::tile::PixelFormat;

use crate::clamp_unit_ratio;
use crate::colormap::ColormapId;

use super::super::palette_cache::PaletteCache;
use super::super::scratch::QUIET_NAN_BITS;
use super::super::snapshot::{
    DrawBandEpoch, DrawDisplayEpoch, DrawTemporalCrossFadeLayer, DrawTemporalCrossFadeSource,
    DrawTemporalDiffLayer, WarpPatchSet, active_rgb_cross_fade_patch_sets,
};
use super::super::uniforms::{
    BandMathReduceUniform, CompositeShaderMode, DynamicUniformArena, UniformSlot,
};
use super::band_math::{
    CompositeUniformSpec, PreparedBandMathScene, bake_band_scenes_to_rgba_slot,
    push_composite_uniform, push_visible_band_scenes,
};
use super::direct::push_display_patch_uniforms;
use super::mesh::OverlayMeshPool;
use super::scratch_epoch::{
    BandMathPassCtx, BandMathUniformCtx, PreparedBandEpoch, begin_color_only_pass,
    clear_float_scratch_to_nan, color_clear_attachment, color_load_attachment,
    record_band_epoch_scratch, record_scratch_single_patches,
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
    pub(super) composite_offset: Option<u32>,
    pub(super) use_rgba_scratch: bool,
    pub(super) colormap: ColormapId,
}

/// Source-specific prepared offsets for a dual-epoch RGB cross-fade layer.
pub(super) enum PreparedCrossFadeKind {
    BandMathRgb {
        epoch_a: Vec<PreparedBandMathScene>,
        epoch_b: Vec<PreparedBandMathScene>,
        /// When `true` (`epoch_b.len() > 1`), Epoch B is baked back-to-front
        /// into `rgba_views[1]` (`rgba_targets = 2`, `29 B/px`) and composited
        /// via `DirectDisplayCrossFade`; when `false`, single-scene Epoch B
        /// renders live via `BandMathRgbCrossFade` (`rgba_targets = 1`).
        bake_b_to_rgba1: bool,
    },
    DirectDisplay {
        epoch_a_offsets: Vec<Vec<Option<u32>>>,
        epoch_b_offsets: Vec<Vec<Option<u32>>>,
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
    (mrt_a, mrt_b): (&[bool], &[bool]),
    opacity: f32,
) -> PreparedTemporalDiff {
    let n = diff.required_input_bands();
    let Some(layer_scissor) = ctx.resolve_scissor(
        layer_id,
        opacity,
        diff.is_ready(),
        diff.active_warp_patch_sets(false, false),
    ) else {
        return PreparedTemporalDiff {
            scissor: None,
            epoch_a: Vec::new(),
            epoch_b: Vec::new(),
            composite_offset: None,
            use_rgba_scratch: false,
            colormap: diff.colormap,
        };
    };

    let mode = diff.shader_mode();
    let scenes_a = push_visible_band_scenes(
        ctx,
        arena,
        layer_scissor,
        &diff.epoch_a,
        n,
        diff.scl_mask_enabled,
        mrt_a,
    );
    let mut epoch_a = Vec::with_capacity(scenes_a.len());
    for scene in scenes_a {
        let reduce_offset = arena.push(&BandMathReduceUniform {
            mode: mode.as_u32(),
            scl_mask_enabled: u32::from(scene.prepared.has_active_mask),
            scl_mask_bits: diff.scl_mask_bits,
            nan_bits: QUIET_NAN_BITS,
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
        diff.scl_mask_enabled,
        mrt_b,
    );
    if epoch_a.is_empty() || epoch_b.is_empty() {
        return PreparedTemporalDiff {
            scissor: None,
            epoch_a,
            epoch_b,
            composite_offset: None,
            use_rgba_scratch: false,
            colormap: diff.colormap,
        };
    }

    if epoch_b.len() == 1 {
        let has_active_mask_b = epoch_b[0].prepared.has_active_mask;
        let composite_offset = push_composite_uniform(
            arena,
            CompositeUniformSpec {
                stretch_min: diff.stretch_min,
                stretch_max: diff.stretch_max,
                invert_colormap: diff.invert_colormap,
                has_active_mask: has_active_mask_b,
                scl_mask_bits: diff.scl_mask_bits,
                diff_slot: n as u32,
                ..CompositeUniformSpec::new(mode, opacity)
            },
        );
        return PreparedTemporalDiff {
            scissor: Some(layer_scissor),
            epoch_a,
            epoch_b,
            composite_offset: Some(composite_offset),
            use_rgba_scratch: false,
            colormap: diff.colormap,
        };
    }

    // Multi-scene Epoch B: bake each scene back-to-front into `rgba_views[0]`
    // with per-scene `has_active_mask` and `opacity = 1.0`, then composite once
    // via `Rgba0Passthrough` with outer layer `opacity`.
    for scene_b in &mut epoch_b {
        let bake_offset = push_composite_uniform(
            arena,
            CompositeUniformSpec {
                stretch_min: diff.stretch_min,
                stretch_max: diff.stretch_max,
                invert_colormap: diff.invert_colormap,
                has_active_mask: scene_b.prepared.has_active_mask,
                scl_mask_bits: diff.scl_mask_bits,
                diff_slot: n as u32,
                ..CompositeUniformSpec::new(mode, 1.0)
            },
        );
        scene_b.bake_composite_offset = Some(bake_offset);
    }
    let composite_offset = push_composite_uniform(
        arena,
        CompositeUniformSpec::new(CompositeShaderMode::Rgba0Passthrough, opacity),
    );

    PreparedTemporalDiff {
        scissor: Some(layer_scissor),
        epoch_a,
        epoch_b,
        composite_offset: Some(composite_offset),
        use_rgba_scratch: true,
        colormap: diff.colormap,
    }
}

struct RgbCrossFadeUniformInputs<'a> {
    rgb_min: [f32; 3],
    rgb_max: [f32; 3],
    rgb_gamma: f32,
    scl_mask_enabled: bool,
    scl_mask_bits: u32,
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
    let mut prep_a = push_visible_band_scenes(
        ctx,
        arena,
        scissor,
        inputs.epoch_a,
        3,
        inputs.scl_mask_enabled,
        inputs.use_mrt.0,
    );
    for scene_a in &mut prep_a {
        let bake_offset = push_composite_uniform(
            arena,
            CompositeUniformSpec {
                rgb_min: inputs.rgb_min,
                rgb_max: inputs.rgb_max,
                rgb_gamma: inputs.rgb_gamma,
                has_active_mask: scene_a.prepared.has_active_mask,
                scl_mask_bits: inputs.scl_mask_bits,
                ..CompositeUniformSpec::new(CompositeShaderMode::RgbComposite, 1.0)
            },
        );
        scene_a.bake_composite_offset = Some(bake_offset);
    }

    let mut prep_b = push_visible_band_scenes(
        ctx,
        arena,
        scissor,
        inputs.epoch_b,
        3,
        inputs.scl_mask_enabled,
        inputs.use_mrt.1,
    );
    let bake_b_to_rgba1 = prep_b.len() > 1;
    let composite_offset = if bake_b_to_rgba1 {
        for scene_b in &mut prep_b {
            let bake_offset = push_composite_uniform(
                arena,
                CompositeUniformSpec {
                    rgb_min: inputs.rgb_min,
                    rgb_max: inputs.rgb_max,
                    rgb_gamma: inputs.rgb_gamma,
                    has_active_mask: scene_b.prepared.has_active_mask,
                    scl_mask_bits: inputs.scl_mask_bits,
                    ..CompositeUniformSpec::new(CompositeShaderMode::RgbComposite, 1.0)
                },
            );
            scene_b.bake_composite_offset = Some(bake_offset);
        }
        push_composite_uniform(
            arena,
            CompositeUniformSpec {
                blend_t: inputs.blend_t,
                ..CompositeUniformSpec::new(
                    CompositeShaderMode::DirectDisplayCrossFade,
                    inputs.opacity,
                )
            },
        )
    } else {
        let has_active_mask_b = prep_b.first().is_some_and(|b| b.prepared.has_active_mask);
        push_composite_uniform(
            arena,
            CompositeUniformSpec {
                rgb_min: inputs.rgb_min,
                rgb_max: inputs.rgb_max,
                rgb_gamma: inputs.rgb_gamma,
                blend_t: inputs.blend_t,
                has_active_mask: has_active_mask_b,
                scl_mask_bits: inputs.scl_mask_bits,
                ..CompositeUniformSpec::new(
                    CompositeShaderMode::BandMathRgbCrossFade,
                    inputs.opacity,
                )
            },
        )
    };
    PreparedTemporalCrossFade {
        scissor: Some(scissor),
        kind: Some(PreparedCrossFadeKind::BandMathRgb {
            epoch_a: prep_a,
            epoch_b: prep_b,
            bake_b_to_rgba1,
        }),
        composite_offset: Some(composite_offset),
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
    // Outer layer opacity applies once during the final fullscreen cross-fade
    // composite so Epoch A/B scratch buffers stay full alpha.
    let epoch_a_offsets = epoch_a
        .iter()
        .map(|s| push_display_patch_uniforms(ctx.meshes, arena, ctx.eye, &s.patches, 1.0))
        .collect();
    let epoch_b_offsets = epoch_b
        .iter()
        .map(|s| push_display_patch_uniforms(ctx.meshes, arena, ctx.eye, &s.patches, 1.0))
        .collect();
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
    use_mrt: (&[bool], &[bool]),
    opacity: f32,
) -> PreparedTemporalCrossFade {
    let scissor = match &cf.source {
        DrawTemporalCrossFadeSource::BandMathRgb {
            scl_mask_enabled,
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
                active_rgb_cross_fade_patch_sets(epoch_a, epoch_b, *scl_mask_enabled, false, false),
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
/// 1. Clear `scratch[N]` to quiet-NaN once strictly across the union scissor
///    `S_AB` so pixels in `S_B \ S_A` never read finite `0.0`.
/// 2. For each ready Epoch A scene, rasterize (`b0..bN` -> `scratch[0..N]`,
///    optional `SCL_A` -> `mask`) and reduce into `scratch[N]` with
///    `LoadOp::Load` (`discard;` in `fs_reduce` preserves earlier valid pixels)
///    using per-scene projected AABB scissors.
/// 3. Rasterize Epoch B: single-scene directly into `scratch[0..N]` + `mask`
///    across `S_AB` (leaving `scratch[N]` intact), or multi-scene baked
///    back-to-front into `rgba_views[0]` via clear-once + `LoadOp::Load`
///    `composite_rgba_bake` (`blend: None`, `dummy_rgba_bind_group`).
pub(super) fn record_temporal_diff_scratch_passes<'a>(
    meshes: &'a OverlayMeshPool,
    palettes: &'a PaletteCache,
    encoder: &mut wgpu::CommandEncoder,
    prepared: &PreparedTemporalDiff,
    diff: &'a DrawTemporalDiffLayer,
    ctx: &BandMathPassCtx<'a>,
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

    // 1. Quiet-NaN clear `scratch[N]` once strictly across the union scissor
    //    `S_AB` before running `LoadOp::Load` reduce passes so pixels in
    //    `S_B \ S_A` (or discarded by all Epoch A scenes) remain quiet-NaN.
    clear_float_scratch_to_nan(encoder, layer_scissor, &float_views[n..=n], ctx);

    // 2. Rasterize and reduce each ready Epoch A scene into `scratch[N]`.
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
            epoch_a.scl.as_ref(),
            &scene_a.epoch,
            ctx,
        ) {
            continue;
        }
        let [sx, sy, sw, sh] = scene_a.scissor;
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

    // 3. Rasterize Epoch B (leaving `scratch[N]` intact).
    if !prepared.use_rgba_scratch {
        let scene_b = &prepared.epoch_b[0];
        let Some(epoch_b) = diff
            .epoch_b
            .get(scene_b.scene_idx)
            .filter(|e| e.has_bands(n))
        else {
            return false;
        };
        // Use union scissor `S_AB` on single-scene Epoch B so pixels in
        // `S_A \ S_B` are quiet-NaN initialized before fullscreen composite.
        return record_band_epoch_scratch(
            meshes,
            encoder,
            layer_scissor,
            &epoch_b.bands[..n],
            epoch_b.scl.as_ref(),
            &scene_b.prepared,
            ctx,
        );
    }

    let palette_bg = palettes
        .colormap_bind_group(diff.colormap)
        .unwrap_or_else(|| palettes.dummy_bind_group());
    bake_band_scenes_to_rgba_slot(
        meshes,
        palette_bg,
        encoder,
        0,
        &diff.epoch_b,
        n,
        &prepared.epoch_b,
        "temporal-diff multi-scene Epoch B rgba0 bake pass",
        ctx,
    )
}

fn record_band_math_rgb_cross_fade_scratch<'a>(
    meshes: &'a OverlayMeshPool,
    palettes: &'a PaletteCache,
    encoder: &mut wgpu::CommandEncoder,
    layer_scissor: [u32; 4],
    epochs: (&'a [DrawBandEpoch], &'a [DrawBandEpoch]),
    prepared: (&[PreparedBandMathScene], &[PreparedBandMathScene], bool),
    ctx: &BandMathPassCtx<'a>,
) -> bool {
    let float_views = ctx.scratch.float_views();
    let rgba_views = ctx.scratch.rgba_views();
    let (epochs_a, epochs_b) = epochs;
    let (prep_a, prep_b, bake_b_to_rgba1) = prepared;
    let needed_rgba = if bake_b_to_rgba1 { 2 } else { 1 };
    if rgba_views.len() < needed_rgba || float_views.len() < 3 {
        return false;
    }
    let palette_bg = palettes.dummy_bind_group();

    // 1. Clear `rgba_scratch[0]` once and bake all ready Epoch A scenes
    //    back-to-front (`blend: None`, `discard;` preserves earlier scenes).
    if !bake_band_scenes_to_rgba_slot(
        meshes,
        palette_bg,
        encoder,
        0,
        epochs_a,
        3,
        prep_a,
        "temporal-crossfade BandMath RGB Epoch A bake",
        ctx,
    ) {
        return false;
    }

    // 2. Multi-scene Epoch B: bake into `rgba_scratch[1]` (`29 B/px`,
    //    composited via `DirectDisplayCrossFade`).
    if bake_b_to_rgba1 {
        return bake_band_scenes_to_rgba_slot(
            meshes,
            palette_bg,
            encoder,
            1,
            epochs_b,
            3,
            prep_b,
            "temporal-crossfade BandMath RGB Epoch B bake",
            ctx,
        );
    }

    // 2b. Single-scene (or unloaded) Epoch B: rasterize into `scratch[0..3]`
    //     + `mask` across the full union scissor `S_AB` so pixels in `S_A \ S_B`
    //     read quiet-NaN and fade Epoch A cleanly.
    let wrote_b = prep_b
        .first()
        .and_then(|scene| {
            epochs_b
                .get(scene.scene_idx)
                .filter(|e| e.has_bands(3))
                .map(|e| (scene, e))
        })
        .is_some_and(|(scene, epoch_b)| {
            record_band_epoch_scratch(
                meshes,
                encoder,
                layer_scissor,
                &epoch_b.bands[..3],
                epoch_b.scl.as_ref(),
                &scene.prepared,
                ctx,
            )
        });
    if !wrote_b {
        clear_float_scratch_to_nan(encoder, layer_scissor, &float_views[..3], ctx);
    }
    true
}

type DisplayCrossFadeHalf<'a> = (&'a [DrawDisplayEpoch], &'a [Vec<Option<u32>>]);

fn record_direct_display_cross_fade_scratch<'a>(
    meshes: &'a OverlayMeshPool,
    encoder: &mut wgpu::CommandEncoder,
    scissor: [u32; 4],
    epochs: [DisplayCrossFadeHalf<'a>; 2],
    ctx: &BandMathPassCtx<'a>,
) -> bool {
    let rgba_views = ctx.scratch.rgba_views();
    if rgba_views.len() < 2 {
        return false;
    }
    let [sx, sy, sw, sh] = scissor;
    for (slot_idx, (scenes, scene_offsets)) in epochs.into_iter().enumerate() {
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
    }
    true
}

/// Record the scratch passes for a 0%-bleed-through dual-epoch RGB cross-fade:
/// - `BandMathRgb`: rasterize & bake Epoch A into `rgba_scratch[0]` (`blend: None`,
///   binding `dummy_rgba_bind_group` on `@group(3)` so zero read/write hazard),
///   then either rasterize single-scene Epoch B into `scratch[0..3]` + `mask`
///   (`rgba_targets = 1`) or bake multi-scene Epoch B into `rgba_scratch[1]`
///   (`rgba_targets = 2`, `29 B/px`).
/// - `DirectDisplay`: rasterize all Epoch A scenes into `rgba_scratch[0]` and
///   all Epoch B scenes into `rgba_scratch[1]` (`blend: None`, `8 B/px`, zero `R32Float`).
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
                epoch_b: prep_b,
                bake_b_to_rgba1,
            },
        ) => record_band_math_rgb_cross_fade_scratch(
            meshes,
            palettes,
            encoder,
            scissor,
            (epoch_a, epoch_b),
            (prep_a, prep_b, *bake_b_to_rgba1),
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
                (epoch_a.as_slice(), epoch_a_offsets.as_slice()),
                (epoch_b.as_slice(), epoch_b_offsets.as_slice()),
            ],
            ctx,
        ),
        _ => false,
    }
}
