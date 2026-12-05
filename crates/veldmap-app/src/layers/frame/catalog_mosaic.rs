//! Per-frame LOD selection, band-scaled single-logical-pyramid tile budgeting,
//! and multi-scene draw assembly (`Direct` / `DisplayMosaic` / `BandMath` /
//! `TemporalDiff` / `TemporalCrossFade` / `TemporalEpochSwipe`) for
//! [`CatalogTemporalMosaic`].

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use crate::render::{
    DrawBandEpoch, DrawDisplayEpoch, DrawDisplayMosaicLayer, DrawOverlayContent, DrawOverlayLayer,
    DrawOverlayTrack, DrawTemporalCrossFadeLayer, DrawTemporalCrossFadeSource,
    DrawTemporalDiffLayer, DrawTemporalEpochSwipeLayer,
};

use super::super::mosaic::{
    CatalogMosaicCompareMode, CatalogSceneSlotKey, CatalogStreamKind, CatalogTemporalMosaic,
};
use super::super::scene_content::SceneContent;
use super::{
    BandEpochSource, BandEpochSyncPolicy, LayerFrameCtx, PrepareFrameCtx, PreparedEpochPlan,
    basemap_hold_max_carrier_level, build_band_math_content, finish_band_epoch_with_policy,
    finish_single_asset_with_policy, per_slot_tile_cap, prepare_scene_content,
};

/// Prepared plans for one epoch's ready scenes.
type PreparedSlotPlans = Vec<(CatalogSceneSlotKey, PreparedEpochPlan)>;

/// Prepared per-frame plans for one [`CatalogTemporalMosaic`] layer.
pub(in crate::layers) struct PreparedCatalogMosaicPlan {
    pub(super) settled: bool,
    pub(super) epoch_a: PreparedSlotPlans,
    pub(super) epoch_b: PreparedSlotPlans,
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

    let (plans_b, plans_a) = prepare_ready_slots_within_budget(cm, &keys_b, &keys_a, ctx);

    PreparedCatalogMosaicPlan {
        settled,
        epoch_a: plans_a,
        epoch_b: plans_b,
    }
}

pub(super) fn prepare_ready_slots_within_budget(
    cm: &mut CatalogTemporalMosaic,
    keys_b: &[CatalogSceneSlotKey],
    keys_a: &[CatalogSceneSlotKey],
    ctx: &PrepareFrameCtx<'_>,
) -> (PreparedSlotPlans, PreparedSlotPlans) {
    // Spatially adjacent MGRS tiles partition the screen rather than
    // multiplying visible tile counts; only active bands and stacked overlap
    // depth on the same MGRS tile multiply VRAM consumption.
    let appetite_bytes = ctx.gpu_cache.proportional_pyramid_byte_cap(
        cm.logical_appetite_weight_bytes(),
        ctx.total_appetite_weight,
    );
    let per_slot_band_bytes = cm
        .observed_tile_bytes()
        .saturating_mul(cm.active_band_weight().max(1));
    let overlap_depth = cm.max_ready_overlap_depth();
    let per_scene_cap = per_slot_tile_cap(
        cm.logical_appetite_weight_bytes(),
        per_slot_band_bytes,
        overlap_depth,
        ctx,
    );
    let qa_enabled = cm.band_math_style().qa_mask_enabled();

    let (mut plans_b, mut plans_a) =
        prepare_all_ready_slots(cm, keys_b, keys_a, qa_enabled, ctx, per_scene_cap);

    // Enforce an aggregate mosaic-wide VRAM cap across all ready MGRS tiles so
    // up to 9 simultaneous tiles never exceed `appetite_bytes` or trigger
    // `RefusedByProtection` stalls on `64 MiB` cache floors.
    let mut current_cap = per_scene_cap;
    for _ in 0..4 {
        let (total_visible_bytes, max_used_cells) =
            aggregate_mosaic_visible_bytes(cm, &plans_b, &plans_a);
        if total_visible_bytes <= appetite_bytes || current_cap <= 1 || max_used_cells <= 1 {
            break;
        }
        let basis = max_used_cells.min(current_cap);
        let scaled =
            (((basis as u128) * (appetite_bytes as u128)) / (total_visible_bytes as u128)) as usize;
        let next_cap = scaled.min(basis.saturating_sub(1)).max(1);
        if next_cap >= current_cap {
            break;
        }
        current_cap = next_cap;
        (plans_b, plans_a) =
            prepare_all_ready_slots(cm, keys_b, keys_a, qa_enabled, ctx, current_cap);
    }

    (plans_b, plans_a)
}

fn prepare_all_ready_slots(
    cm: &mut CatalogTemporalMosaic,
    keys_b: &[CatalogSceneSlotKey],
    keys_a: &[CatalogSceneSlotKey],
    qa_enabled: bool,
    ctx: &PrepareFrameCtx<'_>,
    per_scene_cap: usize,
) -> (PreparedSlotPlans, PreparedSlotPlans) {
    let mut plans_b = Vec::with_capacity(keys_b.len());
    for key in keys_b {
        if let Some(slot) = cm.ready_slot_mut(key) {
            let plan =
                prepare_scene_content(&mut slot.content, qa_enabled, ctx, Some(per_scene_cap));
            plans_b.push((key.clone(), plan));
        }
    }
    let mut plans_a = Vec::with_capacity(keys_a.len());
    for key in keys_a {
        if let Some(slot) = cm.ready_slot_mut(key) {
            let plan =
                prepare_scene_content(&mut slot.content, qa_enabled, ctx, Some(per_scene_cap));
            plans_a.push((key.clone(), plan));
        }
    }
    (plans_b, plans_a)
}

/// Sum unique visible target-cell bytes and track maximum per-asset visible
/// cell count across all prepared ready slots in the mosaic.
fn aggregate_mosaic_visible_bytes(
    cm: &CatalogTemporalMosaic,
    plans_b: &[(CatalogSceneSlotKey, PreparedEpochPlan)],
    plans_a: &[(CatalogSceneSlotKey, PreparedEpochPlan)],
) -> (usize, usize) {
    let mut seen: HashSet<&CatalogSceneSlotKey> = HashSet::new();
    let mut total_bytes = 0usize;
    let mut max_cells = 0usize;
    for (key, plan) in plans_b.iter().chain(plans_a.iter()) {
        if !seen.insert(key) {
            continue;
        }
        let Some(slot) = cm.ready_slot(key) else {
            continue;
        };
        match (&slot.content, plan) {
            (SceneContent::Single(asset), PreparedEpochPlan::Single(asset_plan)) => {
                let n = asset_plan.target_cells.len();
                max_cells = max_cells.max(n);
                total_bytes =
                    total_bytes.saturating_add(n.saturating_mul(asset.observed_tile_bytes()));
            }
            (
                SceneContent::BandSet { bands, qa },
                PreparedEpochPlan::BandMath {
                    bands: bp,
                    qa: qa_plan,
                },
            ) => {
                for (asset, band_plan) in bands.iter().zip(bp) {
                    let n: usize = band_plan
                        .pieces
                        .iter()
                        .map(|(_, p)| p.target_cells.len())
                        .sum();
                    max_cells = max_cells.max(n);
                    total_bytes =
                        total_bytes.saturating_add(n.saturating_mul(asset.observed_tile_bytes()));
                }
                if let (Some(qa_asset), Some(qp)) = (qa.as_deref(), qa_plan) {
                    let n = qp.target_cells.len();
                    max_cells = max_cells.max(n);
                    total_bytes = total_bytes
                        .saturating_add(n.saturating_mul(qa_asset.observed_tile_bytes()));
                }
            }
            _ => {}
        }
    }
    (total_bytes, max_cells)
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
            let warp = finish_single_asset_with_policy(asset, asset_plan, None, true, ctx);
            if !warp.is_empty() {
                out.push((asset.as_ref(), warp));
            }
        }
    }
    out
}

/// Inspect the coarsest qualifying carrier delta (`carrier_level - target_level`)
/// per MGRS tile across optical bands in `plans` (read-only) so `TemporalDiff`
/// can synchronize Epoch A and Epoch B independently per MGRS tile.
///
/// Cells whose coarsest carrier exceeds `basemap_hold_max_carrier_level` (when
/// hold is active for that scene) are ignored so one coarse/failed edge cell
/// withholds only that cell/tile instead of poisoning sharp interior cells or
/// sibling MGRS tiles.
fn probe_band_math_plans_max_delta_by_tile<'a>(
    cm: &'a CatalogTemporalMosaic,
    plans: &[(CatalogSceneSlotKey, PreparedEpochPlan)],
    ctx: &LayerFrameCtx<'_, '_>,
) -> HashMap<Option<&'a str>, u8> {
    let mut max_deltas: HashMap<Option<&'a str>, u8> = HashMap::new();
    for (key, plan) in plans {
        let Some(slot) = cm.ready_slot(key) else {
            continue;
        };
        let tile_id = slot.provenance.mgrs_tile.as_deref();
        let (SceneContent::BandSet { bands, qa }, PreparedEpochPlan::BandMath { bands: bp, .. }) =
            (&slot.content, plan)
        else {
            continue;
        };
        let scene_hold = ctx.effective_basemap_hold(
            true,
            bands
                .iter()
                .map(|a| a.meta().stream_key())
                .chain(qa.as_deref().map(|q| q.meta().stream_key())),
        );
        for (asset, band_plan) in bands.iter().zip(bp) {
            let max_level = asset.meta().max_level();
            for (_, asset_plan) in &band_plan.pieces {
                let hold_max = scene_hold
                    .then(|| basemap_hold_max_carrier_level(asset_plan.target_level, max_level));
                for &(x, y) in &asset_plan.target_cells {
                    let want = asset.meta().tile_key(asset_plan.target_level, x, y);
                    let Some(lvl) = ctx.gpu_cache.carrier_level(&want) else {
                        continue;
                    };
                    if hold_max.is_some_and(|max_lvl| lvl > max_lvl) {
                        continue;
                    }
                    let d = lvl.saturating_sub(asset_plan.target_level);
                    max_deltas
                        .entry(tile_id)
                        .and_modify(|cur| *cur = (*cur).max(d))
                        .or_insert(d);
                }
            }
        }
    }
    max_deltas
}

/// Return per-MGRS-tile `(min_delta, max_delta)` coarseness delta
/// (`carrier_level - target_level`) across all emitted optical band patches.
fn epochs_delta_range_by_tile<'a>(
    epochs: &[(Option<&'a str>, DrawBandEpoch)],
) -> HashMap<Option<&'a str>, (u8, u8)> {
    let mut ranges: HashMap<Option<&'a str>, (u8, u8)> = HashMap::new();
    for (tile_id, epoch) in epochs {
        for band in &epoch.bands {
            for piece in &band.pieces {
                for patch in &piece.warp.patches {
                    let delta = patch.carrier_level.saturating_sub(patch.mesh_key.level);
                    ranges
                        .entry(*tile_id)
                        .and_modify(|(lo, hi)| {
                            *lo = (*lo).min(delta);
                            *hi = (*hi).max(delta);
                        })
                        .or_insert((delta, delta));
                }
            }
        }
    }
    ranges
}

fn finish_band_math_scenes_tagged<'layers>(
    cm: &'layers CatalogTemporalMosaic,
    plans: Vec<(CatalogSceneSlotKey, PreparedEpochPlan)>,
    per_tile_min_delta: Option<&HashMap<Option<&'layers str>, u8>>,
    ctx: &mut LayerFrameCtx<'_, 'layers>,
) -> Vec<(Option<&'layers str>, DrawBandEpoch)> {
    let style = cm.band_math_style();
    let mut out = Vec::with_capacity(plans.len());
    for (key, plan) in plans {
        let Some(slot) = cm.ready_slot(&key) else {
            continue;
        };
        let tile_id = slot.provenance.mgrs_tile.as_deref();
        if let (
            SceneContent::BandSet { bands, qa },
            PreparedEpochPlan::BandMath {
                bands: band_plans,
                qa: qa_plan,
            },
        ) = (&slot.content, plan)
        {
            let policy = BandEpochSyncPolicy {
                min_delta: per_tile_min_delta.and_then(|map| map.get(&tile_id).copied()),
                enforce_basemap_hold: true,
            };
            let (epoch, all_ready) = finish_band_epoch_with_policy(
                BandEpochSource::Assets(bands),
                qa.as_deref(),
                style,
                band_plans,
                qa_plan,
                policy,
                ctx,
            );
            if all_ready {
                out.push((tile_id, epoch));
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
    finish_band_math_scenes_tagged(cm, plans, None, ctx)
        .into_iter()
        .map(|(_, epoch)| epoch)
        .collect()
}

struct SyncedBandMathPair<'layers> {
    finished_a: Vec<(Option<&'layers str>, DrawBandEpoch)>,
    finished_b: Vec<(Option<&'layers str>, DrawBandEpoch)>,
    synced_tiles: HashSet<Option<&'layers str>>,
}

fn finish_synced_band_math_pair<'layers>(
    cm: &'layers CatalogTemporalMosaic,
    plan_a: Vec<(CatalogSceneSlotKey, PreparedEpochPlan)>,
    plan_b: Vec<(CatalogSceneSlotKey, PreparedEpochPlan)>,
    ctx: &mut LayerFrameCtx<'_, 'layers>,
) -> SyncedBandMathPair<'layers> {
    let deltas_a = probe_band_math_plans_max_delta_by_tile(cm, &plan_a, ctx);
    let deltas_b = probe_band_math_plans_max_delta_by_tile(cm, &plan_b, ctx);
    let shared_deltas: HashMap<Option<&str>, u8> = deltas_a
        .iter()
        .filter_map(|(&tile, &da)| deltas_b.get(&tile).map(|&db| (tile, da.max(db))))
        .collect();
    let finished_a = finish_band_math_scenes_tagged(cm, plan_a, Some(&shared_deltas), ctx);
    let finished_b = finish_band_math_scenes_tagged(cm, plan_b, Some(&shared_deltas), ctx);
    let range_a = epochs_delta_range_by_tile(&finished_a);
    let range_b = epochs_delta_range_by_tile(&finished_b);
    let synced_tiles: HashSet<Option<&str>> = range_a
        .iter()
        .filter_map(|(&tile, &(min_a, max_a))| {
            let &(min_b, max_b) = range_b.get(&tile)?;
            (max_a.max(max_b).saturating_sub(min_a.min(min_b)) <= 1).then_some(tile)
        })
        .collect();
    SyncedBandMathPair {
        finished_a,
        finished_b,
        synced_tiles,
    }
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
                let a_scenes = finish_visual_scenes(cm, plan.epoch_a, ctx);
                let b_scenes = finish_visual_scenes(cm, plan.epoch_b, ctx);
                match (a_scenes.is_empty(), b_scenes.is_empty()) {
                    (true, true) => return None,
                    (true, false) => build_visual_content(b_scenes)?,
                    (false, true) => build_visual_content(a_scenes)?,
                    (false, false) => DrawOverlayContent::TemporalCrossFade(Box::new(
                        DrawTemporalCrossFadeLayer {
                            blend_t,
                            source: DrawTemporalCrossFadeSource::DirectDisplay {
                                epoch_a: a_scenes.into_iter().map(|(_, w)| w).collect(),
                                epoch_b: b_scenes.into_iter().map(|(_, w)| w).collect(),
                            },
                        },
                    )),
                }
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
                if style.is_diffable() =>
            {
                let SyncedBandMathPair {
                    finished_a,
                    finished_b,
                    synced_tiles,
                } = finish_synced_band_math_pair(cm, plan.epoch_a, plan.epoch_b, ctx);
                let epochs_a: Vec<DrawBandEpoch> = finished_a
                    .into_iter()
                    .filter_map(|(tile, epoch)| synced_tiles.contains(&tile).then_some(epoch))
                    .collect();
                let epochs_b: Vec<DrawBandEpoch> = finished_b
                    .into_iter()
                    .filter_map(|(tile, epoch)| synced_tiles.contains(&tile).then_some(epoch))
                    .collect();
                let (false, false, Some(expr)) = (
                    epochs_a.is_empty(),
                    epochs_b.is_empty(),
                    style.compiled_expr(),
                ) else {
                    // Hold / loading state: NEVER silently fall back to plain
                    // Epoch B single-date imagery while the UI and legend
                    // display `Δ Diff`.
                    return None;
                };
                let diff = cm.diff_style();
                DrawOverlayContent::TemporalDiff(Box::new(DrawTemporalDiffLayer {
                    expr,
                    diff_sign: style.diff_sign(),
                    colormap: diff.colormap,
                    invert_colormap: diff.invert_colormap,
                    stretch_min: diff.stretch_min as f32,
                    stretch_max: diff.stretch_max as f32,
                    qa_mask: style.draw_qa_mask(),
                    epoch_a: epochs_a,
                    epoch_b: epochs_b,
                }))
            }
            (CatalogStreamKind::BandMath(_), CatalogMosaicCompareMode::CrossFade { blend_t })
                if !plan.epoch_a.is_empty() =>
            {
                let SyncedBandMathPair {
                    finished_a,
                    finished_b,
                    synced_tiles,
                } = finish_synced_band_math_pair(cm, plan.epoch_a, plan.epoch_b, ctx);
                if synced_tiles.is_empty() {
                    // While Epoch A (or Epoch B) is still loading or unsynced, hold
                    // cleanly on opaque single-epoch imagery (zero blank or 50% ghost).
                    if !finished_b.is_empty() {
                        let b_only = finished_b.into_iter().map(|(_, e)| e).collect();
                        build_band_math_content(style, false, b_only)?
                    } else if !finished_a.is_empty() {
                        let a_only = finished_a.into_iter().map(|(_, e)| e).collect();
                        build_band_math_content(style, false, a_only)?
                    } else {
                        return None;
                    }
                } else {
                    let mut synced_a_by_tile: HashMap<Option<&str>, Vec<DrawBandEpoch>> =
                        HashMap::new();
                    for (tile, epoch) in finished_a {
                        if synced_tiles.contains(&tile) {
                            synced_a_by_tile.entry(tile).or_default().push(epoch);
                        }
                    }
                    let mut epochs_a = Vec::with_capacity(finished_b.len());
                    let mut epochs_b = Vec::with_capacity(finished_b.len());
                    for (tile, epoch_b) in finished_b {
                        if synced_tiles.contains(&tile) {
                            if let Some(a_list) = synced_a_by_tile.remove(&tile) {
                                epochs_a.extend(a_list);
                            }
                        } else {
                            // Tile not yet ready/synced in Epoch A: mirror Epoch B into
                            // Epoch A so this tile holds 100% opaque Epoch B (zero 50% ghost).
                            epochs_a.push(epoch_b.clone());
                        }
                        epochs_b.push(epoch_b);
                    }
                    if epochs_a.is_empty() || epochs_b.is_empty() {
                        return None;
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
                            epoch_a: epochs_a,
                            epoch_b: epochs_b,
                        }
                    } else {
                        DrawTemporalCrossFadeSource::BandMathRgb {
                            rgb_min: style.rgb_min().map(|v| v as f32),
                            rgb_max: style.rgb_max().map(|v| v as f32),
                            rgb_gamma: style.rgb_gamma(),
                            rgb_input_is_srgb: false,
                            qa_mask: style.draw_qa_mask(),
                            epoch_a: epochs_a,
                            epoch_b: epochs_b,
                        }
                    };
                    DrawOverlayContent::TemporalCrossFade(Box::new(DrawTemporalCrossFadeLayer {
                        blend_t,
                        source,
                    }))
                }
            }
            (CatalogStreamKind::BandMath(_), CatalogMosaicCompareMode::EpochSwipe)
                if !plan.epoch_a.is_empty() =>
            {
                let epochs_a = finish_band_math_scenes(cm, plan.epoch_a, ctx);
                let epochs_b = finish_band_math_scenes(cm, plan.epoch_b, ctx);
                let a_content = build_band_math_content(style, false, epochs_a);
                let b_content = build_band_math_content(style, false, epochs_b);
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
                build_band_math_content(style, false, epochs_b)?
            }
        };

    Some(DrawOverlayLayer {
        layer_id,
        opacity,
        content,
    })
}
