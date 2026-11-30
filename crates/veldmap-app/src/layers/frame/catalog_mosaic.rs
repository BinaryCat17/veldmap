//! Per-frame LOD selection, band-scaled single-logical-pyramid tile budgeting,
//! and multi-scene draw assembly (`Direct` / `DisplayMosaic` / `BandMath` /
//! `TemporalDiff` / `TemporalCrossFade` / `TemporalEpochSwipe`) for
//! [`CatalogTemporalMosaic`].

use std::time::Instant;

use crate::render::{
    DrawBandEpoch, DrawBandMathLayer, DrawDisplayEpoch, DrawDisplayMosaicLayer, DrawOverlayContent,
    DrawOverlayLayer, DrawOverlayTrack, DrawTemporalCrossFadeLayer, DrawTemporalCrossFadeSource,
    DrawTemporalDiffLayer, DrawTemporalEpochSwipeLayer,
};

use super::super::band_math::BandMathStyle;
use super::super::mosaic::{
    CatalogMosaicCompareMode, CatalogSceneSlotKey, CatalogStreamKind, CatalogTemporalMosaic,
};
use super::super::scene_content::SceneContent;
use super::{
    LayerFrameCtx, PrepareFrameCtx, PreparedEpochPlan, finish_band_set_epoch, finish_single_asset,
    prepare_band_set_plan, prepare_single_asset_with_cap,
};

/// Prepared per-frame plans for one [`CatalogTemporalMosaic`] layer.
pub(in crate::layers) struct PreparedCatalogMosaicPlan {
    pub(super) settled: bool,
    pub(super) epoch_a: Vec<(CatalogSceneSlotKey, PreparedEpochPlan)>,
    pub(super) epoch_b: Vec<(CatalogSceneSlotKey, PreparedEpochPlan)>,
}

fn prepare_scene_content(
    content: &mut SceneContent,
    scl_enabled: bool,
    ctx: &PrepareFrameCtx<'_>,
    per_scene_cap: usize,
) -> PreparedEpochPlan {
    match content {
        SceneContent::Single(asset) => PreparedEpochPlan::Single(prepare_single_asset_with_cap(
            asset,
            ctx,
            Some(per_scene_cap),
        )),
        SceneContent::BandSet { bands, scl } => {
            let (band_plans, scl_plan) = prepare_band_set_plan(
                bands,
                scl.as_deref_mut(),
                scl_enabled,
                ctx,
                Some(per_scene_cap),
            );
            PreparedEpochPlan::BandMath {
                bands: band_plans,
                scl: scl_plan,
            }
        }
    }
}

pub(super) fn prepare_catalog_mosaic_layer(
    cm: &mut CatalogTemporalMosaic,
    ctx: &PrepareFrameCtx<'_>,
) -> PreparedCatalogMosaicPlan {
    let settled = cm.update_for_camera(
        ctx.camera,
        ctx.frustum,
        ctx.viewport_mpp,
        ctx.width_px,
        ctx.height_px,
        Instant::now(),
    );
    if cm.is_too_coarse() {
        return PreparedCatalogMosaicPlan {
            settled,
            epoch_a: Vec::new(),
            epoch_b: Vec::new(),
        };
    }

    let keys_b: Vec<CatalogSceneSlotKey> =
        cm.planned_epoch_b().iter().map(|p| p.key.clone()).collect();
    let keys_a: Vec<CatalogSceneSlotKey> = if cm.has_active_comparison() {
        cm.planned_epoch_a().iter().map(|p| p.key.clone()).collect()
    } else {
        Vec::new()
    };

    let ready_count = keys_b
        .iter()
        .chain(keys_a.iter())
        .filter(|k| cm.ready_slot(k).is_some())
        .count();
    if ready_count == 0 {
        return PreparedCatalogMosaicPlan {
            settled,
            epoch_a: Vec::new(),
            epoch_b: Vec::new(),
        };
    }

    // Divide the mosaic's band-scaled logical pyramid tile budget across all
    // visible open scenes so N MGRS tiles never starve the planetary basemap.
    let mosaic_weight = cm.logical_appetite_weight_bytes();
    let appetite_bytes = ctx
        .gpu_cache
        .proportional_pyramid_byte_cap(mosaic_weight, ctx.total_appetite_weight);
    let mosaic_cap_tiles = (appetite_bytes / cm.observed_tile_bytes()).max(1);
    let per_scene_cap = (mosaic_cap_tiles / ready_count.max(1)).max(1);
    let scl_enabled = cm.band_math_style().scl_mask_enabled();

    let mut plans_b = Vec::with_capacity(keys_b.len());
    for key in keys_b {
        if let Some(slot) = cm.ready_slot_mut(&key) {
            let plan = prepare_scene_content(&mut slot.content, scl_enabled, ctx, per_scene_cap);
            plans_b.push((key, plan));
        }
    }
    let mut plans_a = Vec::with_capacity(keys_a.len());
    for key in keys_a {
        if let Some(slot) = cm.ready_slot_mut(&key) {
            let plan = prepare_scene_content(&mut slot.content, scl_enabled, ctx, per_scene_cap);
            plans_a.push((key, plan));
        }
    }

    PreparedCatalogMosaicPlan {
        settled,
        epoch_a: plans_a,
        epoch_b: plans_b,
    }
}

fn finish_visual_scenes<'layers>(
    cm: &'layers CatalogTemporalMosaic,
    plans: Vec<(CatalogSceneSlotKey, PreparedEpochPlan)>,
    ctx: &mut LayerFrameCtx<'_, 'layers>,
) -> Vec<(&'layers super::super::asset::RasterAsset, DrawDisplayEpoch)> {
    let mut out = Vec::with_capacity(plans.len());
    for (key, plan) in plans {
        let Some(slot) = cm.ready_slot(&key) else {
            continue;
        };
        if let (SceneContent::Single(asset), PreparedEpochPlan::Single(asset_plan)) =
            (&slot.content, plan)
        {
            let warp = finish_single_asset(asset, asset_plan, ctx);
            if !warp.is_empty() {
                out.push((asset.as_ref(), warp));
            }
        }
    }
    out
}

fn finish_band_math_scenes<'layers>(
    cm: &'layers CatalogTemporalMosaic,
    plans: Vec<(CatalogSceneSlotKey, PreparedEpochPlan)>,
    ctx: &mut LayerFrameCtx<'_, 'layers>,
) -> Vec<DrawBandEpoch> {
    let mut out = Vec::with_capacity(plans.len());
    for (key, plan) in plans {
        let Some(slot) = cm.ready_slot(&key) else {
            continue;
        };
        if let (
            SceneContent::BandSet { bands, scl },
            PreparedEpochPlan::BandMath {
                bands: band_plans,
                scl: scl_plan,
            },
        ) = (&slot.content, plan)
        {
            let (epoch, all_ready) =
                finish_band_set_epoch(bands, scl.as_deref(), band_plans, scl_plan, ctx);
            if all_ready {
                out.push(epoch);
            }
        }
    }
    out
}

fn build_visual_content(
    mut scenes: Vec<(&super::super::asset::RasterAsset, DrawDisplayEpoch)>,
) -> Option<DrawOverlayContent> {
    if scenes.is_empty() {
        return None;
    }
    if scenes.len() == 1 {
        let (_, warp) = scenes.pop()?;
        return (!warp.is_empty()).then_some(DrawOverlayContent::Direct {
            track: DrawOverlayTrack::Display,
            warp,
        });
    }
    Some(DrawOverlayContent::DisplayMosaic(Box::new(
        DrawDisplayMosaicLayer {
            scenes: scenes.into_iter().map(|(_, w)| w).collect(),
        },
    )))
}

fn build_band_math_content(
    style: &BandMathStyle,
    epochs: Vec<DrawBandEpoch>,
) -> Option<DrawOverlayContent> {
    if epochs.is_empty() {
        return None;
    }
    Some(DrawOverlayContent::BandMath(Box::new(DrawBandMathLayer {
        formula: style.formula(),
        colormap: style.colormap(),
        invert_colormap: style.invert_colormap(),
        stretch_min: style.stretch_min() as f32,
        stretch_max: style.stretch_max() as f32,
        rgb_min: style.rgb_min().map(|v| v as f32),
        rgb_max: style.rgb_max().map(|v| v as f32),
        rgb_gamma: style.rgb_gamma(),
        scl_mask_enabled: style.scl_mask_enabled(),
        scl_mask_bits: style.scl_mask_bits(),
        epochs,
    })))
}

pub(super) fn finish_catalog_mosaic_layer<'layers>(
    layer_id: u64,
    opacity: f32,
    cm: &'layers CatalogTemporalMosaic,
    plan: PreparedCatalogMosaicPlan,
    ctx: &mut LayerFrameCtx<'_, 'layers>,
) -> Option<DrawOverlayLayer> {
    let stream_kind = cm.active_stream_kind()?;
    if cm.is_too_coarse() {
        return None;
    }

    let style = cm.band_math_style();
    let compare = if cm.has_active_comparison() {
        cm.compare()
    } else {
        CatalogMosaicCompareMode::Single
    };

    let content =
        match (stream_kind, compare) {
            (CatalogStreamKind::Visual, CatalogMosaicCompareMode::CrossFade { blend_t })
                if !plan.epoch_a.is_empty() =>
            {
                let a_scenes: Vec<DrawDisplayEpoch> = finish_visual_scenes(cm, plan.epoch_a, ctx)
                    .into_iter()
                    .map(|(_, w)| w)
                    .collect();
                let b_scenes: Vec<DrawDisplayEpoch> = finish_visual_scenes(cm, plan.epoch_b, ctx)
                    .into_iter()
                    .map(|(_, w)| w)
                    .collect();
                (!a_scenes.is_empty() || !b_scenes.is_empty()).then(|| {
                    DrawOverlayContent::TemporalCrossFade(Box::new(DrawTemporalCrossFadeLayer {
                        blend_t,
                        source: DrawTemporalCrossFadeSource::DirectDisplay {
                            epoch_a: a_scenes,
                            epoch_b: b_scenes,
                        },
                    }))
                })?
            }
            (CatalogStreamKind::Visual, CatalogMosaicCompareMode::EpochSwipe)
                if !plan.epoch_a.is_empty() =>
            {
                let a_scenes = finish_visual_scenes(cm, plan.epoch_a, ctx);
                let b_scenes = finish_visual_scenes(cm, plan.epoch_b, ctx);
                let a_content = build_visual_content(a_scenes);
                let b_content = build_visual_content(b_scenes);
                match (a_content, b_content) {
                    (Some(epoch_a), Some(epoch_b)) => DrawOverlayContent::TemporalEpochSwipe(
                        Box::new(DrawTemporalEpochSwipeLayer { epoch_a, epoch_b }),
                    ),
                    (Some(only), None) | (None, Some(only)) => only,
                    (None, None) => return None,
                }
            }
            (CatalogStreamKind::Visual, _) => {
                let b_scenes = finish_visual_scenes(cm, plan.epoch_b, ctx);
                build_visual_content(b_scenes)?
            }
            (CatalogStreamKind::BandMath(_), CatalogMosaicCompareMode::ScalarDiff)
                if style.formula().is_scalar() && !plan.epoch_a.is_empty() =>
            {
                let epochs_a = finish_band_math_scenes(cm, plan.epoch_a, ctx);
                let epochs_b = finish_band_math_scenes(cm, plan.epoch_b, ctx);
                if !epochs_a.is_empty() && !epochs_b.is_empty() {
                    let diff = cm.diff_style();
                    DrawOverlayContent::TemporalDiff(Box::new(DrawTemporalDiffLayer {
                        formula: Some(style.formula()),
                        colormap: diff.colormap,
                        invert_colormap: diff.invert_colormap,
                        stretch_min: diff.stretch_min as f32,
                        stretch_max: diff.stretch_max as f32,
                        scl_mask_enabled: style.scl_mask_enabled(),
                        scl_mask_bits: style.scl_mask_bits(),
                        epoch_a: epochs_a,
                        epoch_b: epochs_b,
                    }))
                } else {
                    build_band_math_content(style, epochs_b)?
                }
            }
            (CatalogStreamKind::BandMath(_), CatalogMosaicCompareMode::CrossFade { blend_t })
                if !style.formula().is_scalar() && !plan.epoch_a.is_empty() =>
            {
                let epochs_a = finish_band_math_scenes(cm, plan.epoch_a, ctx);
                let epochs_b = finish_band_math_scenes(cm, plan.epoch_b, ctx);
                (!epochs_a.is_empty() || !epochs_b.is_empty()).then(|| {
                    DrawOverlayContent::TemporalCrossFade(Box::new(DrawTemporalCrossFadeLayer {
                        blend_t,
                        source: DrawTemporalCrossFadeSource::BandMathRgb {
                            rgb_min: style.rgb_min().map(|v| v as f32),
                            rgb_max: style.rgb_max().map(|v| v as f32),
                            rgb_gamma: style.rgb_gamma(),
                            scl_mask_enabled: style.scl_mask_enabled(),
                            scl_mask_bits: style.scl_mask_bits(),
                            epoch_a: epochs_a,
                            epoch_b: epochs_b,
                        },
                    }))
                })?
            }
            (CatalogStreamKind::BandMath(_), CatalogMosaicCompareMode::EpochSwipe)
                if !plan.epoch_a.is_empty() =>
            {
                let epochs_a = finish_band_math_scenes(cm, plan.epoch_a, ctx);
                let epochs_b = finish_band_math_scenes(cm, plan.epoch_b, ctx);
                let a_content = build_band_math_content(style, epochs_a);
                let b_content = build_band_math_content(style, epochs_b);
                match (a_content, b_content) {
                    (Some(epoch_a), Some(epoch_b)) => DrawOverlayContent::TemporalEpochSwipe(
                        Box::new(DrawTemporalEpochSwipeLayer { epoch_a, epoch_b }),
                    ),
                    (Some(only), None) | (None, Some(only)) => only,
                    (None, None) => return None,
                }
            }
            (CatalogStreamKind::BandMath(_), _) => {
                let epochs_b = finish_band_math_scenes(cm, plan.epoch_b, ctx);
                build_band_math_content(style, epochs_b)?
            }
        };

    Some(DrawOverlayLayer {
        layer_id,
        opacity,
        content,
    })
}
