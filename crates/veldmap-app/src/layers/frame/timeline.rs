//! Per-frame `Timeline` epoch preparation, adjacent-epoch prefetch enqueueing,
//! and dual-epoch scalar diff / 0%-bleed-through RGB cross-fade draw assembly.

use crate::render::{
    DrawBandEpoch, DrawOverlayContent, DrawOverlayLayer, DrawScratchBand,
    DrawTemporalCrossFadeLayer, DrawTemporalCrossFadeSource, DrawTemporalDiffLayer,
    DrawTemporalEpochSwipeLayer,
};

use super::super::band_math::BandMathStyle;
use super::super::jobs::ScheduledAssetWork;
use super::super::layer::OverlayLayer;
use super::super::scene_content::SceneContent;
use super::super::style::LayerStyle;
use super::super::timeline::{
    TIMELINE_PREFETCH_CAP_TILES, TimelineCompareMode, TimelineDiffStyle, TimelineLayerData,
};
use super::{
    LayerFrameCtx, PrepareFrameCtx, PreparedEpochPlan, PreparedLayerPlan,
    build_band_math_draw_layer, build_direct_draw_layer, finish_band_set_epoch,
    finish_single_asset, prepare_band_set_plan, prepare_single_asset_with_cap,
};

fn prepare_epoch_content(
    content: &mut SceneContent,
    scl_enabled: bool,
    ctx: &PrepareFrameCtx<'_>,
    cap_override: Option<usize>,
) -> PreparedEpochPlan {
    match content {
        SceneContent::Single(asset) => {
            PreparedEpochPlan::Single(prepare_single_asset_with_cap(asset, ctx, cap_override))
        }
        SceneContent::BandSet { bands, scl } => {
            let (band_plans, scl_plan) =
                prepare_band_set_plan(bands, scl.as_deref_mut(), scl_enabled, ctx, cap_override);
            PreparedEpochPlan::BandMath {
                bands: band_plans,
                scl: scl_plan,
            }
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
    let scl_enabled = tl.scl_mask_enabled();

    // Clear `wanted` on all open epochs outside {active, ref, prev, next}.
    tl.clear_unneeded_wanted(&needed);

    let active = active_idx.and_then(|idx| {
        let content = tl.epoch_content_mut(idx)?;
        Some((idx, prepare_epoch_content(content, scl_enabled, ctx, None)))
    });
    let ref_epoch = ref_idx.and_then(|idx| {
        let content = tl.epoch_content_mut(idx)?;
        Some((idx, prepare_epoch_content(content, scl_enabled, ctx, None)))
    });
    let mut prefetch = Vec::with_capacity(2);
    for idx in prefetch_indices.into_iter().flatten() {
        if let Some(content) = tl.epoch_content_mut(idx) {
            prefetch.push((
                idx,
                prepare_epoch_content(content, scl_enabled, ctx, Some(TIMELINE_PREFETCH_CAP_TILES)),
            ));
        }
    }
    PreparedLayerPlan::Timeline {
        active,
        ref_epoch,
        prefetch,
    }
}

fn enqueue_prefetch_epoch<'layers>(
    content: &'layers SceneContent,
    plan: PreparedEpochPlan,
    ctx: &mut LayerFrameCtx<'_, 'layers>,
) {
    match (content, plan) {
        (SceneContent::Single(asset), PreparedEpochPlan::Single(asset_plan))
            if !asset_plan.target_cells.is_empty() =>
        {
            ctx.scheduled_work.push(ScheduledAssetWork {
                asset,
                ladder_cells: asset_plan.ladder_cells,
                is_prefetch: true,
            });
        }
        (
            SceneContent::BandSet { bands, scl },
            PreparedEpochPlan::BandMath { bands: bp, scl: sp },
        ) => {
            for (asset, band_plan) in bands.iter().zip(bp) {
                if !band_plan.target_cells.is_empty() {
                    ctx.scheduled_work.push(ScheduledAssetWork {
                        asset,
                        ladder_cells: band_plan.ladder_cells,
                        is_prefetch: true,
                    });
                }
            }
            if let (Some(scl_asset), Some(scl_plan)) = (scl.as_deref(), sp)
                && !scl_plan.target_cells.is_empty()
            {
                ctx.scheduled_work.push(ScheduledAssetWork {
                    asset: scl_asset,
                    ladder_cells: scl_plan.ladder_cells,
                    is_prefetch: true,
                });
            }
        }
        _ => {}
    }
}

fn finish_single_epoch_draw<'layers>(
    layer_id: u64,
    opacity: f32,
    content: &'layers SceneContent,
    single_style: Option<&LayerStyle>,
    bm_style: Option<&BandMathStyle>,
    plan: PreparedEpochPlan,
    ctx: &mut LayerFrameCtx<'_, 'layers>,
) -> Option<DrawOverlayLayer> {
    match (content, plan) {
        (SceneContent::Single(asset), PreparedEpochPlan::Single(asset_plan)) => {
            let warp = finish_single_asset(asset, asset_plan, ctx);
            let style = single_style?;
            build_direct_draw_layer(layer_id, opacity, asset, style, warp)
        }
        (
            SceneContent::BandSet { bands, scl },
            PreparedEpochPlan::BandMath { bands: bp, scl: sp },
        ) => {
            let (epoch, all_ready) = finish_band_set_epoch(bands, scl.as_deref(), bp, sp, ctx);
            let style = bm_style?;
            all_ready.then(|| build_band_math_draw_layer(layer_id, opacity, style, epoch))
        }
        _ => None,
    }
}

struct TimelineDrawPair<'layers> {
    layer_id: u64,
    opacity: f32,
    single_style: Option<&'layers LayerStyle>,
    bm_style: Option<&'layers BandMathStyle>,
    ref_content: &'layers SceneContent,
    ref_plan: PreparedEpochPlan,
    active_content: &'layers SceneContent,
    active_plan: PreparedEpochPlan,
}

fn finish_timeline_scalar_diff<'layers>(
    pair: TimelineDrawPair<'layers>,
    diff: TimelineDiffStyle,
    ctx: &mut LayerFrameCtx<'_, 'layers>,
) -> Option<DrawOverlayLayer> {
    let TimelineDrawPair {
        layer_id,
        opacity,
        single_style,
        bm_style,
        ref_content,
        ref_plan,
        active_content,
        active_plan,
    } = pair;
    let can_diff =
        ref_content.supports_scalar_diff(bm_style) && active_content.supports_scalar_diff(bm_style);
    match (ref_content, ref_plan, active_content, active_plan) {
        (
            SceneContent::BandSet {
                bands: bands_a_assets,
                scl: scl_a_asset,
            },
            PreparedEpochPlan::BandMath {
                bands: bands_a,
                scl: scl_a,
            },
            SceneContent::BandSet {
                bands: bands_b_assets,
                scl: scl_b_asset,
            },
            PreparedEpochPlan::BandMath {
                bands: bands_b,
                scl: scl_b,
            },
        ) if can_diff => {
            let style = bm_style?;
            let (epoch_a, ready_a) =
                finish_band_set_epoch(bands_a_assets, scl_a_asset.as_deref(), bands_a, scl_a, ctx);
            let (epoch_b, ready_b) =
                finish_band_set_epoch(bands_b_assets, scl_b_asset.as_deref(), bands_b, scl_b, ctx);
            if !ready_b {
                return None;
            }
            if !ready_a {
                return Some(build_band_math_draw_layer(
                    layer_id, opacity, style, epoch_b,
                ));
            }
            Some(DrawOverlayLayer {
                layer_id,
                opacity,
                content: DrawOverlayContent::TemporalDiff(Box::new(DrawTemporalDiffLayer {
                    formula: Some(style.formula()),
                    colormap: diff.colormap,
                    invert_colormap: diff.invert_colormap,
                    stretch_min: diff.stretch_min as f32,
                    stretch_max: diff.stretch_max as f32,
                    scl_mask_enabled: style.scl_mask_enabled(),
                    scl_mask_bits: style.scl_mask_bits(),
                    epoch_a: vec![epoch_a],
                    epoch_b: vec![epoch_b],
                })),
            })
        }
        (
            SceneContent::Single(asset_a),
            PreparedEpochPlan::Single(plan_a),
            SceneContent::Single(asset_b),
            PreparedEpochPlan::Single(plan_b),
        ) if can_diff => {
            let warp_a = finish_single_asset(asset_a, plan_a, ctx);
            let warp_b = finish_single_asset(asset_b, plan_b, ctx);
            if warp_b.is_empty() {
                return None;
            }
            if warp_a.is_empty() {
                let style_b = single_style?;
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
                    epoch_a: vec![DrawBandEpoch {
                        bands: vec![DrawScratchBand {
                            warp: warp_a,
                            scale: scale_a as f32,
                            offset: offset_a as f32,
                        }],
                        scl: None,
                    }],
                    epoch_b: vec![DrawBandEpoch {
                        bands: vec![DrawScratchBand {
                            warp: warp_b,
                            scale: scale_b as f32,
                            offset: offset_b as f32,
                        }],
                        scl: None,
                    }],
                })),
            })
        }
        (_, _, active_c, active_p) => finish_single_epoch_draw(
            layer_id,
            opacity,
            active_c,
            single_style,
            bm_style,
            active_p,
            ctx,
        ),
    }
}

fn finish_timeline_cross_fade<'layers>(
    pair: TimelineDrawPair<'layers>,
    blend_t: f32,
    ctx: &mut LayerFrameCtx<'_, 'layers>,
) -> Option<DrawOverlayLayer> {
    let TimelineDrawPair {
        layer_id,
        opacity,
        single_style,
        bm_style,
        ref_content,
        ref_plan,
        active_content,
        active_plan,
    } = pair;
    let can_fade =
        ref_content.supports_cross_fade(bm_style) && active_content.supports_cross_fade(bm_style);
    match (ref_content, ref_plan, active_content, active_plan) {
        (
            SceneContent::BandSet {
                bands: bands_a_assets,
                scl: scl_a_asset,
            },
            PreparedEpochPlan::BandMath {
                bands: bands_a,
                scl: scl_a,
            },
            SceneContent::BandSet {
                bands: bands_b_assets,
                scl: scl_b_asset,
            },
            PreparedEpochPlan::BandMath {
                bands: bands_b,
                scl: scl_b,
            },
        ) if can_fade => {
            let style = bm_style?;
            let (epoch_a, ready_a) =
                finish_band_set_epoch(bands_a_assets, scl_a_asset.as_deref(), bands_a, scl_a, ctx);
            let (epoch_b, ready_b) =
                finish_band_set_epoch(bands_b_assets, scl_b_asset.as_deref(), bands_b, scl_b, ctx);
            (ready_a || ready_b).then(|| DrawOverlayLayer {
                layer_id,
                opacity,
                content: DrawOverlayContent::TemporalCrossFade(Box::new(
                    DrawTemporalCrossFadeLayer {
                        blend_t,
                        source: DrawTemporalCrossFadeSource::BandMathRgb {
                            rgb_min: style.rgb_min().map(|v| v as f32),
                            rgb_max: style.rgb_max().map(|v| v as f32),
                            rgb_gamma: style.rgb_gamma(),
                            scl_mask_enabled: style.scl_mask_enabled(),
                            scl_mask_bits: style.scl_mask_bits(),
                            epoch_a: vec![epoch_a],
                            epoch_b: vec![epoch_b],
                        },
                    },
                )),
            })
        }
        (
            SceneContent::Single(asset_a),
            PreparedEpochPlan::Single(plan_a),
            SceneContent::Single(asset_b),
            PreparedEpochPlan::Single(plan_b),
        ) if can_fade => {
            let epoch_a = finish_single_asset(asset_a, plan_a, ctx);
            let epoch_b = finish_single_asset(asset_b, plan_b, ctx);
            (!epoch_a.is_empty() || !epoch_b.is_empty()).then(|| DrawOverlayLayer {
                layer_id,
                opacity,
                content: DrawOverlayContent::TemporalCrossFade(Box::new(
                    DrawTemporalCrossFadeLayer {
                        blend_t,
                        source: DrawTemporalCrossFadeSource::DirectDisplay {
                            epoch_a: vec![epoch_a],
                            epoch_b: vec![epoch_b],
                        },
                    },
                )),
            })
        }
        (_, _, active_c, active_p) => finish_single_epoch_draw(
            layer_id,
            opacity,
            active_c,
            single_style,
            bm_style,
            active_p,
            ctx,
        ),
    }
}

pub(super) fn finish_timeline_layer<'layers>(
    layer: &'layers OverlayLayer,
    tl: &'layers TimelineLayerData,
    active_plan: Option<(usize, PreparedEpochPlan)>,
    ref_plan: Option<(usize, PreparedEpochPlan)>,
    prefetch_plans: Vec<(usize, PreparedEpochPlan)>,
    ctx: &mut LayerFrameCtx<'_, 'layers>,
) -> Option<DrawOverlayLayer> {
    // Enqueue adjacent prefetched epochs (`active_idx ± 1`) with `is_prefetch = true`
    // so two-sweep round-robin schedules them strictly after primary rendered assets.
    for (idx, p_plan) in prefetch_plans {
        if let Some(content) = tl.epoch_content(idx) {
            enqueue_prefetch_epoch(content, p_plan, ctx);
        }
    }

    let layer_id = layer.id().raw();
    let opacity = layer.opacity();
    let (active_idx, active_plan) = active_plan?;
    let active_content = tl.epoch_content(active_idx)?;
    let single_style = tl.single_layer_style();
    let bm_style = tl.band_math_style();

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
                    single_style,
                    bm_style,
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
                    single_style,
                    bm_style,
                    ref_content,
                    ref_plan,
                    active_content,
                    active_plan,
                },
                blend_t,
                ctx,
            )
        }
        (TimelineCompareMode::EpochSwipe { .. }, Some((ref_content, ref_plan))) => {
            let draw_a = finish_single_epoch_draw(
                layer_id,
                opacity,
                ref_content,
                single_style,
                bm_style,
                ref_plan,
                ctx,
            );
            let draw_b = finish_single_epoch_draw(
                layer_id,
                opacity,
                active_content,
                single_style,
                bm_style,
                active_plan,
                ctx,
            );
            match (draw_a, draw_b) {
                (Some(a), Some(b)) => Some(DrawOverlayLayer {
                    layer_id,
                    opacity,
                    content: DrawOverlayContent::TemporalEpochSwipe(Box::new(
                        DrawTemporalEpochSwipeLayer {
                            epoch_a: a.content,
                            epoch_b: b.content,
                        },
                    )),
                }),
                (Some(only), None) | (None, Some(only)) => Some(only),
                (None, None) => None,
            }
        }
        _ => finish_single_epoch_draw(
            layer_id,
            opacity,
            active_content,
            single_style,
            bm_style,
            active_plan,
            ctx,
        ),
    }
}
