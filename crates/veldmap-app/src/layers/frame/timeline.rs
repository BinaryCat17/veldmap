//! Per-frame `Timeline` epoch preparation, adjacent-epoch prefetch scheduling,
//! and dual-epoch scalar diff / 0%-bleed-through RGB cross-fade draw assembly.

use veldmap_core::tile::PixelFormat;

use crate::render::{
    DrawBandEpoch, DrawOverlayContent, DrawOverlayLayer, DrawScratchBand,
    DrawTemporalCrossFadeLayer, DrawTemporalCrossFadeSource, DrawTemporalDiffLayer,
};

use super::super::jobs::schedule_asset_rungs;
use super::super::layer::OverlayLayer;
use super::super::timeline::{
    TIMELINE_PREFETCH_CAP_TILES, TimelineCompareMode, TimelineDiffStyle, TimelineEpochContent,
    TimelineLayerData,
};
use super::{
    LayerFrameCtx, PrepareFrameCtx, PreparedEpochPlan, PreparedLayerPlan,
    build_band_math_draw_layer, build_direct_draw_layer, finish_band_math_epoch,
    finish_single_asset, prepare_band_math_plan, prepare_single_asset_with_cap,
};

fn prepare_epoch_content(
    content: &mut TimelineEpochContent,
    ctx: &PrepareFrameCtx<'_>,
    cap_override: Option<usize>,
) -> PreparedEpochPlan {
    match content {
        TimelineEpochContent::Single { asset, .. } => {
            PreparedEpochPlan::Single(prepare_single_asset_with_cap(asset, ctx, cap_override))
        }
        TimelineEpochContent::BandMath(bm) => {
            let (bands, scl) = prepare_band_math_plan(bm, ctx, cap_override);
            PreparedEpochPlan::BandMath { bands, scl }
        }
    }
}

pub(super) fn prepare_timeline_layer(
    tl: &mut TimelineLayerData,
    ctx: &PrepareFrameCtx<'_>,
) -> PreparedLayerPlan {
    let [active_idx, ref_idx] = tl.render_epoch_indices();
    let prefetch_indices = tl.adjacent_prefetch_indices();
    let needed = tl.needed_epoch_indices();

    // Clear `wanted` on all open epochs outside {active, ref, prev, next}.
    tl.clear_unneeded_wanted(&needed);

    let active = active_idx.and_then(|idx| {
        let content = tl.epoch_content_mut(idx)?;
        Some((idx, prepare_epoch_content(content, ctx, None)))
    });
    let ref_epoch = ref_idx.and_then(|idx| {
        let content = tl.epoch_content_mut(idx)?;
        Some((idx, prepare_epoch_content(content, ctx, None)))
    });
    let mut prefetch = Vec::with_capacity(2);
    for idx in prefetch_indices.into_iter().flatten() {
        if let Some(content) = tl.epoch_content_mut(idx) {
            prefetch.push((
                idx,
                prepare_epoch_content(content, ctx, Some(TIMELINE_PREFETCH_CAP_TILES)),
            ));
        }
    }
    PreparedLayerPlan::Timeline {
        active,
        ref_epoch,
        prefetch,
    }
}

fn schedule_prefetch_epoch(
    content: &TimelineEpochContent,
    plan: PreparedEpochPlan,
    ctx: &mut LayerFrameCtx<'_>,
) {
    match (content, plan) {
        (TimelineEpochContent::Single { asset, .. }, PreparedEpochPlan::Single(asset_plan))
            if !asset_plan.target_cells.is_empty() =>
        {
            schedule_asset_rungs(
                asset,
                &asset_plan.ladder_cells,
                ctx.runtime,
                ctx.gpu_cache,
                ctx.pending,
            );
        }
        (TimelineEpochContent::BandMath(bm), PreparedEpochPlan::BandMath { bands, scl }) => {
            for (asset, band_plan) in bm.bands.iter().zip(bands) {
                if !band_plan.target_cells.is_empty() {
                    schedule_asset_rungs(
                        asset,
                        &band_plan.ladder_cells,
                        ctx.runtime,
                        ctx.gpu_cache,
                        ctx.pending,
                    );
                }
            }
            if let (Some(scl_asset), Some(scl_plan)) = (&bm.scl, scl)
                && !scl_plan.target_cells.is_empty()
            {
                schedule_asset_rungs(
                    scl_asset,
                    &scl_plan.ladder_cells,
                    ctx.runtime,
                    ctx.gpu_cache,
                    ctx.pending,
                );
            }
        }
        _ => {}
    }
}

fn finish_single_epoch_draw(
    layer_id: u64,
    opacity: f32,
    content: &TimelineEpochContent,
    plan: PreparedEpochPlan,
    ctx: &mut LayerFrameCtx<'_>,
) -> Option<DrawOverlayLayer> {
    match (content, plan) {
        (TimelineEpochContent::Single { asset, style }, PreparedEpochPlan::Single(asset_plan)) => {
            let warp = finish_single_asset(asset, asset_plan, ctx);
            build_direct_draw_layer(layer_id, opacity, asset, style, warp)
        }
        (TimelineEpochContent::BandMath(bm), PreparedEpochPlan::BandMath { bands, scl }) => {
            let (epoch, all_ready) = finish_band_math_epoch(bm, bands, scl, ctx);
            all_ready.then(|| build_band_math_draw_layer(layer_id, opacity, &bm.style, epoch))
        }
        _ => None,
    }
}

struct TimelineDrawPair<'a> {
    layer_id: u64,
    opacity: f32,
    ref_content: &'a TimelineEpochContent,
    ref_plan: PreparedEpochPlan,
    active_content: &'a TimelineEpochContent,
    active_plan: PreparedEpochPlan,
}

fn finish_timeline_scalar_diff(
    pair: TimelineDrawPair<'_>,
    diff: TimelineDiffStyle,
    ctx: &mut LayerFrameCtx<'_>,
) -> Option<DrawOverlayLayer> {
    let TimelineDrawPair {
        layer_id,
        opacity,
        ref_content,
        ref_plan,
        active_content,
        active_plan,
    } = pair;
    match (ref_content, ref_plan, active_content, active_plan) {
        (
            TimelineEpochContent::BandMath(bm_a),
            PreparedEpochPlan::BandMath {
                bands: bands_a,
                scl: scl_a,
            },
            TimelineEpochContent::BandMath(bm_b),
            PreparedEpochPlan::BandMath {
                bands: bands_b,
                scl: scl_b,
            },
        ) if bm_a.style.formula.is_scalar() && bm_b.style.formula.is_scalar() => {
            let (epoch_a, ready_a) = finish_band_math_epoch(bm_a, bands_a, scl_a, ctx);
            let (epoch_b, ready_b) = finish_band_math_epoch(bm_b, bands_b, scl_b, ctx);
            if !ready_b {
                return None;
            }
            if !ready_a {
                // Fall back to already-scheduled Epoch B while Epoch A's
                // first tiles upload, preventing a blank-frame flash.
                return Some(build_band_math_draw_layer(
                    layer_id,
                    opacity,
                    &bm_b.style,
                    epoch_b,
                ));
            }
            Some(DrawOverlayLayer {
                layer_id,
                opacity,
                content: DrawOverlayContent::TemporalDiff(Box::new(DrawTemporalDiffLayer {
                    formula: Some(bm_b.style.formula),
                    colormap: diff.colormap,
                    invert_colormap: diff.invert_colormap,
                    stretch_min: diff.stretch_min as f32,
                    stretch_max: diff.stretch_max as f32,
                    scl_mask_enabled: bm_b.style.scl_mask_enabled,
                    scl_mask_bits: bm_b.style.scl_mask_bits,
                    epoch_a,
                    epoch_b,
                })),
            })
        }
        (
            TimelineEpochContent::Single { asset: asset_a, .. },
            PreparedEpochPlan::Single(plan_a),
            TimelineEpochContent::Single {
                asset: asset_b,
                style: style_b,
            },
            PreparedEpochPlan::Single(plan_b),
        ) if asset_a.meta().spec.format == PixelFormat::R32Float
            && asset_b.meta().spec.format == PixelFormat::R32Float =>
        {
            let warp_a = finish_single_asset(asset_a, plan_a, ctx);
            let warp_b = finish_single_asset(asset_b, plan_b, ctx);
            if warp_b.is_empty() {
                return None;
            }
            if warp_a.is_empty() {
                return build_direct_draw_layer(layer_id, opacity, asset_b, style_b, warp_b);
            }
            let (scale_a, offset_a) = asset_a.band_scale_offset();
            let (scale_b, offset_b) = asset_b.band_scale_offset();
            Some(DrawOverlayLayer {
                layer_id,
                opacity,
                content: DrawOverlayContent::TemporalDiff(Box::new(DrawTemporalDiffLayer {
                    formula: None,
                    colormap: diff.colormap,
                    invert_colormap: diff.invert_colormap,
                    stretch_min: diff.stretch_min as f32,
                    stretch_max: diff.stretch_max as f32,
                    scl_mask_enabled: false,
                    scl_mask_bits: 0,
                    epoch_a: DrawBandEpoch {
                        bands: vec![DrawScratchBand {
                            warp: warp_a,
                            scale: scale_a as f32,
                            offset: offset_a as f32,
                        }],
                        scl: None,
                    },
                    epoch_b: DrawBandEpoch {
                        bands: vec![DrawScratchBand {
                            warp: warp_b,
                            scale: scale_b as f32,
                            offset: offset_b as f32,
                        }],
                        scl: None,
                    },
                })),
            })
        }
        (_, _, active_c, active_p) => {
            finish_single_epoch_draw(layer_id, opacity, active_c, active_p, ctx)
        }
    }
}

fn finish_timeline_cross_fade(
    pair: TimelineDrawPair<'_>,
    blend_t: f32,
    ctx: &mut LayerFrameCtx<'_>,
) -> Option<DrawOverlayLayer> {
    let TimelineDrawPair {
        layer_id,
        opacity,
        ref_content,
        ref_plan,
        active_content,
        active_plan,
    } = pair;
    match (ref_content, ref_plan, active_content, active_plan) {
        (
            TimelineEpochContent::BandMath(bm_a),
            PreparedEpochPlan::BandMath {
                bands: bands_a,
                scl: scl_a,
            },
            TimelineEpochContent::BandMath(bm_b),
            PreparedEpochPlan::BandMath {
                bands: bands_b,
                scl: scl_b,
            },
        ) if !bm_a.style.formula.is_scalar()
            && !bm_b.style.formula.is_scalar()
            && bm_a.bands.len() >= 3
            && bm_b.bands.len() >= 3 =>
        {
            let (epoch_a, ready_a) = finish_band_math_epoch(bm_a, bands_a, scl_a, ctx);
            let (epoch_b, ready_b) = finish_band_math_epoch(bm_b, bands_b, scl_b, ctx);
            (ready_a || ready_b).then(|| DrawOverlayLayer {
                layer_id,
                opacity,
                content: DrawOverlayContent::TemporalCrossFade(Box::new(
                    DrawTemporalCrossFadeLayer {
                        blend_t,
                        source: DrawTemporalCrossFadeSource::BandMathRgb {
                            rgb_min: bm_b.style.rgb_min.map(|v| v as f32),
                            rgb_max: bm_b.style.rgb_max.map(|v| v as f32),
                            rgb_gamma: bm_b.style.rgb_gamma,
                            scl_mask_enabled: bm_b.style.scl_mask_enabled,
                            scl_mask_bits: bm_b.style.scl_mask_bits,
                            epoch_a,
                            epoch_b,
                        },
                    },
                )),
            })
        }
        (
            TimelineEpochContent::Single { asset: asset_a, .. },
            PreparedEpochPlan::Single(plan_a),
            TimelineEpochContent::Single { asset: asset_b, .. },
            PreparedEpochPlan::Single(plan_b),
        ) if asset_a.meta().spec.format == PixelFormat::Rgba8UnormSrgb
            && asset_b.meta().spec.format == PixelFormat::Rgba8UnormSrgb =>
        {
            let epoch_a = finish_single_asset(asset_a, plan_a, ctx);
            let epoch_b = finish_single_asset(asset_b, plan_b, ctx);
            (!epoch_a.is_empty() || !epoch_b.is_empty()).then(|| DrawOverlayLayer {
                layer_id,
                opacity,
                content: DrawOverlayContent::TemporalCrossFade(Box::new(
                    DrawTemporalCrossFadeLayer {
                        blend_t,
                        source: DrawTemporalCrossFadeSource::DirectDisplay { epoch_a, epoch_b },
                    },
                )),
            })
        }
        (_, _, active_c, active_p) => {
            finish_single_epoch_draw(layer_id, opacity, active_c, active_p, ctx)
        }
    }
}

pub(super) fn finish_timeline_layer(
    layer: &OverlayLayer,
    tl: &TimelineLayerData,
    active_plan: Option<(usize, PreparedEpochPlan)>,
    ref_plan: Option<(usize, PreparedEpochPlan)>,
    prefetch_plans: Vec<(usize, PreparedEpochPlan)>,
    ctx: &mut LayerFrameCtx<'_>,
) -> Option<DrawOverlayLayer> {
    // Always schedule adjacent prefetched epochs (`active_idx ± 1`) onto the
    // decode/remote pools while keeping them out of the rendered DrawSnapshot.
    for (idx, p_plan) in prefetch_plans {
        if let Some(content) = tl.epoch_content(idx) {
            schedule_prefetch_epoch(content, p_plan, ctx);
        }
    }

    let layer_id = layer.id().raw();
    let opacity = layer.opacity();
    let (active_idx, active_plan) = active_plan?;
    let active_content = tl.epoch_content(active_idx)?;

    let resolved_ref = ref_plan.and_then(|(ref_idx, plan)| {
        let content = tl.epoch_content(ref_idx)?;
        Some((content, plan))
    });

    match (tl.compare(), resolved_ref) {
        (TimelineCompareMode::ScalarDiff { .. }, Some((ref_content, ref_plan))) => {
            finish_timeline_scalar_diff(
                TimelineDrawPair {
                    layer_id,
                    opacity,
                    ref_content,
                    ref_plan,
                    active_content,
                    active_plan,
                },
                tl.diff_style(),
                ctx,
            )
        }
        (TimelineCompareMode::CrossFade { blend_t, .. }, Some((ref_content, ref_plan))) => {
            finish_timeline_cross_fade(
                TimelineDrawPair {
                    layer_id,
                    opacity,
                    ref_content,
                    ref_plan,
                    active_content,
                    active_plan,
                },
                blend_t,
                ctx,
            )
        }
        _ => finish_single_epoch_draw(layer_id, opacity, active_content, active_plan, ctx),
    }
}
