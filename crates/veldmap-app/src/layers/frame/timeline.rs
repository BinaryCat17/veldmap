//! Per-frame `Timeline` epoch preparation, adjacent-epoch prefetch enqueueing,
//! and dual-epoch scalar diff / 0%-bleed-through RGB cross-fade draw assembly.

use veldmap_core::expr::{CompiledBandExpr, DiffSign};

use crate::render::{
    DrawBandEpoch, DrawOverlayContent, DrawOverlayLayer, DrawQaMaskConfig, DrawScratchBand,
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
    BandEpochSource, LayerFrameCtx, PrepareFrameCtx, PreparedEpochPlan, PreparedLayerPlan,
    band_source_is_srgb_u8, build_band_math_draw_layer, build_direct_draw_layer, finish_band_epoch,
    finish_single_asset, prepare_scene_content,
};

pub(super) fn prepare_timeline_layer(
    tl: &mut TimelineLayerData,
    ctx: &PrepareFrameCtx<'_>,
) -> PreparedLayerPlan {
    let [active_idx, ref_idx] = tl.render_epoch_indices();
    let prefetch_indices = tl.adjacent_prefetch_indices();
    let needed = tl.needed_epoch_indices();
    let qa_enabled = tl.qa_mask_enabled();

    // Clear `wanted` on all open epochs outside {active, ref, prev, next}.
    tl.clear_unneeded_wanted(&needed);

    let active = active_idx.and_then(|idx| {
        let content = tl.epoch_content_mut(idx)?;
        Some((idx, prepare_scene_content(content, qa_enabled, ctx, None)))
    });
    let ref_epoch = ref_idx.and_then(|idx| {
        let content = tl.epoch_content_mut(idx)?;
        Some((idx, prepare_scene_content(content, qa_enabled, ctx, None)))
    });
    let mut prefetch = Vec::with_capacity(2);
    for idx in prefetch_indices.into_iter().flatten() {
        if let Some(content) = tl.epoch_content_mut(idx) {
            prefetch.push((
                idx,
                prepare_scene_content(content, qa_enabled, ctx, Some(TIMELINE_PREFETCH_CAP_TILES)),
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
            SceneContent::BandSet { bands, qa },
            PreparedEpochPlan::BandMath { bands: bp, qa: qp },
        ) => {
            for (asset, band_plan) in bands.iter().zip(bp) {
                for (_, piece_plan) in band_plan.pieces {
                    if !piece_plan.target_cells.is_empty() {
                        ctx.scheduled_work.push(ScheduledAssetWork {
                            asset,
                            ladder_cells: piece_plan.ladder_cells,
                            is_prefetch: true,
                        });
                    }
                }
            }
            if let (Some(qa_asset), Some(qa_plan)) = (qa.as_deref(), qp)
                && !qa_plan.target_cells.is_empty()
            {
                ctx.scheduled_work.push(ScheduledAssetWork {
                    asset: qa_asset,
                    ladder_cells: qa_plan.ladder_cells,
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
            SceneContent::BandSet { bands, qa },
            PreparedEpochPlan::BandMath { bands: bp, qa: qp },
        ) => {
            let style = bm_style?;
            let source = BandEpochSource::Assets(bands);
            let rgb_input_is_srgb = band_source_is_srgb_u8(source, style);
            let (epoch, all_ready) = finish_band_epoch(source, qa.as_deref(), style, bp, qp, ctx);
            all_ready.then(|| {
                build_band_math_draw_layer(layer_id, opacity, style, rgb_input_is_srgb, epoch)
            })
        }
        _ => None,
    }
}

pub(super) struct TimelineDrawPair<'layers> {
    pub(super) layer_id: u64,
    pub(super) opacity: f32,
    pub(super) single_style: Option<&'layers LayerStyle>,
    pub(super) bm_style: Option<&'layers BandMathStyle>,
    pub(super) ref_content: &'layers SceneContent,
    pub(super) ref_plan: PreparedEpochPlan,
    pub(super) active_content: &'layers SceneContent,
    pub(super) active_plan: PreparedEpochPlan,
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
                qa: qa_a_asset,
            },
            PreparedEpochPlan::BandMath {
                bands: bands_a,
                qa: qa_a,
            },
            SceneContent::BandSet {
                bands: bands_b_assets,
                qa: qa_b_asset,
            },
            PreparedEpochPlan::BandMath {
                bands: bands_b,
                qa: qa_b,
            },
        ) if can_diff => {
            let style = bm_style?;
            let expr = style.compiled_expr()?;
            let (epoch_a, ready_a) = finish_band_epoch(
                BandEpochSource::Assets(bands_a_assets),
                qa_a_asset.as_deref(),
                style,
                bands_a,
                qa_a,
                ctx,
            );
            let (epoch_b, ready_b) = finish_band_epoch(
                BandEpochSource::Assets(bands_b_assets),
                qa_b_asset.as_deref(),
                style,
                bands_b,
                qa_b,
                ctx,
            );
            if !ready_b {
                return None;
            }
            if !ready_a {
                let rgb_input_is_srgb =
                    band_source_is_srgb_u8(BandEpochSource::Assets(bands_b_assets), style);
                return Some(build_band_math_draw_layer(
                    layer_id,
                    opacity,
                    style,
                    rgb_input_is_srgb,
                    epoch_b,
                ));
            }
            Some(DrawOverlayLayer {
                layer_id,
                opacity,
                content: DrawOverlayContent::TemporalDiff(Box::new(DrawTemporalDiffLayer {
                    expr,
                    diff_sign: style.diff_sign(),
                    colormap: diff.colormap,
                    invert_colormap: diff.invert_colormap,
                    stretch_min: diff.stretch_min as f32,
                    stretch_max: diff.stretch_max as f32,
                    qa_mask: style.draw_qa_mask(),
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
            let single_expr = CompiledBandExpr::single_band();
            Some(DrawOverlayLayer {
                layer_id,
                opacity,
                content: DrawOverlayContent::TemporalDiff(Box::new(DrawTemporalDiffLayer {
                    expr: single_expr,
                    diff_sign: DiffSign::PostMinusPre,
                    colormap: diff.colormap,
                    invert_colormap: diff.invert_colormap,
                    stretch_min: diff.stretch_min as f32,
                    stretch_max: diff.stretch_max as f32,
                    qa_mask: DrawQaMaskConfig::default(),
                    epoch_a: vec![DrawBandEpoch {
                        bands: vec![DrawScratchBand::new_with_nodata(
                            warp_a,
                            scale_a as f32,
                            offset_a as f32,
                            asset_a.scientific_nodata_u16(),
                        )],
                        qa: None,
                    }],
                    epoch_b: vec![DrawBandEpoch {
                        bands: vec![DrawScratchBand::new_with_nodata(
                            warp_b,
                            scale_b as f32,
                            offset_b as f32,
                            asset_b.scientific_nodata_u16(),
                        )],
                        qa: None,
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

pub(super) fn finish_timeline_cross_fade<'layers>(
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
                qa: qa_a_asset,
            },
            PreparedEpochPlan::BandMath {
                bands: bands_a,
                qa: qa_a,
            },
            SceneContent::BandSet {
                bands: bands_b_assets,
                qa: qa_b_asset,
            },
            PreparedEpochPlan::BandMath {
                bands: bands_b,
                qa: qa_b,
            },
        ) if can_fade => {
            let style = bm_style?;
            let (epoch_a, ready_a) = finish_band_epoch(
                BandEpochSource::Assets(bands_a_assets),
                qa_a_asset.as_deref(),
                style,
                bands_a,
                qa_a,
                ctx,
            );
            let (epoch_b, ready_b) = finish_band_epoch(
                BandEpochSource::Assets(bands_b_assets),
                qa_b_asset.as_deref(),
                style,
                bands_b,
                qa_b,
                ctx,
            );
            let srgb_a = band_source_is_srgb_u8(BandEpochSource::Assets(bands_a_assets), style);
            let srgb_b = band_source_is_srgb_u8(BandEpochSource::Assets(bands_b_assets), style);
            match (ready_a, ready_b) {
                (false, false) => return None,
                (false, true) => {
                    return Some(build_band_math_draw_layer(
                        layer_id, opacity, style, srgb_b, epoch_b,
                    ));
                }
                (true, false) => {
                    return Some(build_band_math_draw_layer(
                        layer_id, opacity, style, srgb_a, epoch_a,
                    ));
                }
                (true, true) => {}
            }
            let source = if style.is_scalar() {
                let expr = style.compiled_expr()?;
                DrawTemporalCrossFadeSource::BandMathScalar {
                    expr: Box::new(expr),
                    colormap: style.colormap(),
                    invert_colormap: style.invert_colormap(),
                    stretch_min: style.stretch_min() as f32,
                    stretch_max: style.stretch_max() as f32,
                    qa_mask: style.draw_qa_mask(),
                    epoch_a: vec![epoch_a],
                    epoch_b: vec![epoch_b],
                }
            } else {
                DrawTemporalCrossFadeSource::BandMathRgb {
                    rgb_min: style.rgb_min().map(|v| v as f32),
                    rgb_max: style.rgb_max().map(|v| v as f32),
                    rgb_gamma: style.rgb_gamma(),
                    rgb_input_is_srgb: srgb_b && srgb_a,
                    qa_mask: style.draw_qa_mask(),
                    epoch_a: vec![epoch_a],
                    epoch_b: vec![epoch_b],
                }
            };
            Some(DrawOverlayLayer {
                layer_id,
                opacity,
                content: DrawOverlayContent::TemporalCrossFade(Box::new(
                    DrawTemporalCrossFadeLayer { blend_t, source },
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
            match (epoch_a.is_empty(), epoch_b.is_empty()) {
                (true, true) => None,
                (true, false) => {
                    build_direct_draw_layer(layer_id, opacity, asset_b, single_style?, epoch_b)
                }
                (false, true) => {
                    build_direct_draw_layer(layer_id, opacity, asset_a, single_style?, epoch_a)
                }
                (false, false) => Some(DrawOverlayLayer {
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
                }),
            }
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
