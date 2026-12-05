//! Per-frame UI-thread overlay LOD selection, frustum culling, wanted-set
//! reconciliation, and immutable [`DrawOverlayLayer`] patch assembly across
//! `SingleRaster`, multi-asset `BandMath`, and multi-temporal `Timeline`
//! layers.

mod catalog_mosaic;
mod dem_mosaic;
mod timeline;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use veldmap_core::geo::{Camera, CullFrustum, Frame};
use veldmap_core::tile::{
    CarrierLayout, PixelFormat, RASTER_TILE_SIZE, StreamKey, TileKey, cell_image_rect,
    cell_uv_rect, grid_dim, level_segments, level_size,
};

use crate::gpu_tiles::GpuTileCache;
use crate::render::{
    DrawBandEpoch, DrawBandMathLayer, DrawOverlayContent, DrawOverlayLayer, DrawOverlayPatch,
    DrawOverlayTrack, DrawScaledPatchSet, DrawScratchBand, DrawScratchMask, OverlayMeshKey,
    OverlayVertexLayout, WarpPatchSet,
};

use super::asset::RasterAsset;
use super::band_math::{BandMathBand, BandMathOperand, BandMathStyle, qa_gpu_nodata_value};
use super::dem_mosaic::GeocellCoord;
use super::jobs::ScheduledAssetWork;
use super::layer::{LayerKind, OverlayLayer};
use super::scene_content::SceneContent;
use super::style::LayerStyle;

use catalog_mosaic::{
    PreparedCatalogMosaicPlan, finish_catalog_mosaic_layer, prepare_catalog_mosaic_layer,
};
use dem_mosaic::{finish_dem_mosaic_layer, prepare_dem_mosaic_layer};
use timeline::{finish_timeline_layer, prepare_timeline_layer};

fn build_draw_track(asset: &RasterAsset, style: &LayerStyle) -> DrawOverlayTrack {
    let spec = asset.meta().spec;
    match spec.format {
        PixelFormat::Rgba8UnormSrgb => DrawOverlayTrack::Display,
        PixelFormat::R32Float if style.is_relief() => {
            let (scale, offset) = asset.band_scale_offset();
            let z_to_m = asset.vertical_to_metres();
            DrawOverlayTrack::Relief(
                style
                    .relief()
                    .to_track_params((scale * z_to_m) as f32, (offset * z_to_m) as f32),
            )
        }
        PixelFormat::R32Float => {
            let (scale, offset) = asset.band_scale_offset();
            let sci = style.scientific();
            DrawOverlayTrack::Scientific {
                scale: scale as f32,
                offset: offset as f32,
                stretch_min: sci.min() as f32,
                stretch_max: sci.max() as f32,
                log10_db: sci.preset().is_log10_db(),
                colormap: sci.colormap(),
                invert_colormap: sci.invert_colormap(),
                nodata_u16: None,
            }
        }
        PixelFormat::R16Uint if spec.is_scientific_u16() => {
            let (scale, offset) = asset.band_scale_offset();
            let sci = style.scientific();
            DrawOverlayTrack::Scientific {
                scale: scale as f32,
                offset: offset as f32,
                stretch_min: sci.min() as f32,
                stretch_max: sci.max() as f32,
                log10_db: sci.preset().is_log10_db(),
                colormap: sci.colormap(),
                invert_colormap: sci.invert_colormap(),
                nodata_u16: asset.scientific_nodata_u16(),
            }
        }
        PixelFormat::R8Uint | PixelFormat::R16Uint => DrawOverlayTrack::Categorical {
            source: asset.source_id(),
            palette: style.categorical_palette(),
            custom_color_map: style.custom_color_map().cloned(),
            nodata_value: asset.categorical_nodata_value(),
        },
    }
}

/// Shared read-only inputs for Phase 1 (`prepare_layer_wanted`), before the
/// frame-wide unioned `reconcile_pointwise_streams` pass runs.
pub(super) struct PrepareFrameCtx<'a> {
    pub(super) camera: &'a Camera,
    pub(super) width_px: u32,
    pub(super) height_px: u32,
    pub(super) frustum: &'a CullFrustum,
    pub(super) viewport_mpp: f64,
    pub(super) gpu_cache: &'a GpuTileCache,
    pub(super) total_appetite_weight: u64,
}

/// Per-frame shared inputs passed down to [`finish_scheduled_layer`].
pub(super) struct LayerFrameCtx<'a, 'layers> {
    pub(super) gpu_cache: &'a mut GpuTileCache,
    pub(super) carrier_keys: &'a mut HashSet<TileKey>,
    pub(super) scheduled_work: &'a mut Vec<ScheduledAssetWork<'layers>>,
    pub(super) auto_streaming_halted: bool,
    pub(super) in_flight_streams: &'a HashSet<StreamKey>,
}

impl LayerFrameCtx<'_, '_> {
    /// Resolve whether basemap hold should be enforced for an asset or scene.
    ///
    /// While online (`!auto_streaming_halted`), honors `requested`. While
    /// Offline or `Pause / Metered` (`auto_streaming_halted`), disables
    /// basemap hold once no tile fetches remain in flight for the scene so
    /// cached coarse tiles still render offline.
    pub(super) fn effective_basemap_hold(
        &self,
        requested: bool,
        streams: impl IntoIterator<Item = StreamKey>,
    ) -> bool {
        if !requested {
            return false;
        }
        if !self.auto_streaming_halted {
            return true;
        }
        streams
            .into_iter()
            .any(|sk| self.in_flight_streams.contains(&sk))
    }
}

pub(super) struct PreparedAssetPlan {
    img_w: u32,
    img_h: u32,
    target_level: u8,
    pub(super) target_cells: Vec<(u32, u32)>,
    pub(super) ladder_cells: Vec<(u8, Vec<(u32, u32)>)>,
}

/// Prepared LOD & visible-cell plan for one band input (1 element with `None`
/// coord for single-asset bands; `N` elements with `Some(GeocellCoord)` for
/// virtual `DemMosaic` operands).
pub(super) struct PreparedBandPlan {
    pub(super) pieces: Vec<(Option<GeocellCoord>, PreparedAssetPlan)>,
}

impl PreparedBandPlan {
    pub(super) fn single(plan: PreparedAssetPlan) -> Self {
        Self {
            pieces: vec![(None, plan)],
        }
    }

    pub(super) fn geocells(plans: Vec<(GeocellCoord, PreparedAssetPlan)>) -> Self {
        Self {
            pieces: plans.into_iter().map(|(c, p)| (Some(c), p)).collect(),
        }
    }
}

pub(super) enum PreparedEpochPlan {
    Single(PreparedAssetPlan),
    BandMath {
        bands: Vec<PreparedBandPlan>,
        qa: Option<PreparedAssetPlan>,
    },
}

pub(super) enum PreparedLayerPlan {
    Leaf(PreparedEpochPlan),
    Timeline {
        active: Option<(usize, PreparedEpochPlan)>,
        ref_epoch: Option<(usize, PreparedEpochPlan)>,
        prefetch: Vec<(usize, PreparedEpochPlan)>,
    },
    DemMosaic(Vec<(GeocellCoord, PreparedAssetPlan)>),
    CatalogMosaic(PreparedCatalogMosaicPlan),
}

impl PreparedLayerPlan {
    pub(super) const fn catalog_mosaic_settled(&self) -> Option<bool> {
        match self {
            Self::CatalogMosaic(plan) => Some(plan.settled),
            _ => None,
        }
    }
}

/// Select the finest fitting pyramid rung whose visible cells fit within
/// `cap_tiles`, returning `(target_level, visible_cells)`.
fn select_target_rung(
    asset: &mut RasterAsset,
    sharpest: u8,
    cap_tiles: usize,
    frustum: &CullFrustum,
) -> (u8, Vec<(u32, u32)>) {
    let max_level = asset.meta().max_level();
    let finest = asset
        .meta()
        .finest_fitting_level()
        .map_or(max_level, |fit| sharpest.max(fit));

    let mut level = finest.min(max_level);
    loop {
        let cells = asset.geo_mut().visible_cells(level, frustum);
        if cells.len() <= cap_tiles || level >= max_level {
            return (level, cells);
        }
        level = level.saturating_add(1);
    }
}

/// Compact a full coarse-to-fine pyramid ladder for remote COGs by stepping in
/// stride-2 rungs from `target_level` up to `max_level`, skipping redundant
/// intermediate overview rungs (~35% less overview traffic while preserving
/// smooth progressive loading and keeping 10 m (`max=5`) & 20 m (`max=4`)
/// Sentinel-2 bands aligned on rung `2` and `0`).
pub(super) fn lean_remote_ladder(full_ladder: &[u8]) -> Vec<u8> {
    if full_ladder.len() <= 2 {
        return full_ladder.to_vec();
    }
    let top = full_ladder[0];
    let target = *full_ladder.last().unwrap_or(&top);
    let mut rungs = vec![target];
    let mut cur = target.saturating_add(2);
    while cur < top {
        // Avoid scheduling `top - 1` immediately below the apex rung; jumping
        // straight from `top` to `top - 2` (or `target + 2`) saves an extra
        // overview HTTP fetch while still stepping down smoothly.
        if cur.saturating_add(1) < top && full_ladder.contains(&cur) {
            rungs.push(cur);
        }
        cur = cur.saturating_add(2);
    }
    if *rungs.last().unwrap_or(&top) != top {
        rungs.push(top);
    }
    rungs.reverse();
    rungs
}

/// Walk upward through `TileKey::parent()` until `key.level >= min_level`.
pub(super) fn ancestor_at_least_level(mut key: TileKey, min_level: u8) -> Option<TileKey> {
    while key.level < min_level {
        key = key.parent()?;
    }
    Some(key)
}

/// Coarsest carrier pyramid level allowed to present over the basemap for
/// `(target_level, max_level)` when basemap hold is active.
///
/// When zoomed into fine detail (`target_level <= 2`), withholds apex
/// overviews coarser than `target_level + 2` (e.g. `level 5` 320 m/px when
/// targeting `level 0` 10 m/px) until a `<= 40 m/px` (`level <= 2`) carrier is
/// available. If `max_level <= target_level + 2`, renders as soon as available.
pub(super) const fn basemap_hold_max_carrier_level(target_level: u8, max_level: u8) -> u8 {
    if target_level <= 2 {
        let floor = target_level.saturating_add(2);
        if floor < max_level { floor } else { max_level }
    } else {
        max_level
    }
}

/// Carrier-level synchronization and basemap-hold policy for
/// [`finish_band_epoch_with_policy`].
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct BandEpochSyncPolicy {
    /// Additional minimum coarseness delta (`carrier_level - target_level`)
    /// enforced across the epoch (used by `TemporalDiff` to synchronize
    /// Epoch A and Epoch B to a shared coarse rung).
    pub(super) min_delta: Option<u8>,
    /// Enforce the basemap hold resolution floor so ultra-blurry `320 m/px`
    /// apex overviews never overwrite a sharp basemap.
    pub(super) enforce_basemap_hold: bool,
}

pub(super) fn prepare_single_asset_with_cap(
    asset: &mut RasterAsset,
    ctx: &PrepareFrameCtx<'_>,
    cap_override: Option<usize>,
) -> PreparedAssetPlan {
    prepare_single_asset_with_cap_and_min_level(asset, ctx, cap_override, 0)
}

pub(super) fn prepare_single_asset_with_cap_and_min_level(
    asset: &mut RasterAsset,
    ctx: &PrepareFrameCtx<'_>,
    cap_override: Option<usize>,
    min_target_level: u8,
) -> PreparedAssetPlan {
    let desc = asset.description();
    let (img_w, img_h) = (desc.width, desc.height);
    let max_level = asset.meta().max_level();

    let cap_tiles = match cap_override {
        Some(cap) => cap.max(1),
        None => {
            let weight = asset.appetite_weight_bytes();
            let appetite_bytes = ctx
                .gpu_cache
                .proportional_pyramid_byte_cap(weight, ctx.total_appetite_weight);
            (appetite_bytes / asset.observed_tile_bytes()).max(1)
        }
    };

    let sharpest = asset
        .geo()
        .frame()
        .sharpest_level(img_w, img_h, ctx.viewport_mpp, max_level)
        .max(min_target_level)
        .min(max_level);
    let (target_level, target_cells) = select_target_rung(asset, sharpest, cap_tiles, ctx.frustum);

    let full_ladder = asset.meta().ladder(target_level);
    let ladder = if asset.is_remote() {
        lean_remote_ladder(&full_ladder)
    } else {
        full_ladder
    };
    let mut ladder_cells: Vec<(u8, Vec<(u32, u32)>)> = Vec::with_capacity(ladder.len());
    for &rung in &ladder {
        let cells = if rung == target_level {
            target_cells.clone()
        } else {
            asset.geo_mut().visible_cells(rung, ctx.frustum)
        };
        ladder_cells.push((rung, cells));
    }

    update_wanted(asset, img_w, img_h, &ladder_cells);

    PreparedAssetPlan {
        img_w,
        img_h,
        target_level,
        target_cells,
        ladder_cells,
    }
}

pub(super) fn prepare_band_set_plan(
    bands: &mut [RasterAsset],
    qa: Option<&mut RasterAsset>,
    qa_enabled: bool,
    ctx: &PrepareFrameCtx<'_>,
    cap_override: Option<usize>,
) -> (Vec<PreparedBandPlan>, Option<PreparedAssetPlan>) {
    let band_plans = bands
        .iter_mut()
        .map(|b| PreparedBandPlan::single(prepare_single_asset_with_cap(b, ctx, cap_override)))
        .collect();
    let qa_plan = if let Some(qa_asset) = qa {
        if qa_enabled {
            Some(prepare_single_asset_with_cap(qa_asset, ctx, cap_override))
        } else {
            qa_asset.clear_wanted();
            None
        }
    } else {
        None
    };
    (band_plans, qa_plan)
}

pub(super) fn prepare_scene_content(
    content: &mut SceneContent,
    qa_enabled: bool,
    ctx: &PrepareFrameCtx<'_>,
    cap_override: Option<usize>,
) -> PreparedEpochPlan {
    match content {
        SceneContent::Single(asset) => {
            PreparedEpochPlan::Single(prepare_single_asset_with_cap(asset, ctx, cap_override))
        }
        SceneContent::BandSet { bands, qa } => {
            let (band_plans, qa_plan) =
                prepare_band_set_plan(bands, qa.as_deref_mut(), qa_enabled, ctx, cap_override);
            PreparedEpochPlan::BandMath {
                bands: band_plans,
                qa: qa_plan,
            }
        }
    }
}

/// Compute the per-band visible-cell tile cap for each open slot of a mosaic.
///
/// Spatially adjacent tiles (MGRS tiles / DEM geocells) partition the screen
/// rather than multiplying visible tile count, so we divide the mosaic's
/// proportional VRAM byte budget by `per_slot_band_bytes * overlap_depth`
/// instead of total `ready_count` (preventing multi-scene `BandMath` mosaics
/// from starving down to coarse overviews).
pub(super) fn per_slot_tile_cap(
    mosaic_weight: u64,
    per_slot_band_bytes: usize,
    overlap_depth: usize,
    ctx: &PrepareFrameCtx<'_>,
) -> usize {
    let appetite_bytes = ctx
        .gpu_cache
        .proportional_pyramid_byte_cap(mosaic_weight, ctx.total_appetite_weight);
    let effective_tile_bytes = per_slot_band_bytes
        .max(1)
        .saturating_mul(overlap_depth.max(1));
    (appetite_bytes / effective_tile_bytes).max(1)
}

pub(super) fn finish_single_asset<'layers>(
    asset: &'layers RasterAsset,
    plan: PreparedAssetPlan,
    ctx: &mut LayerFrameCtx<'_, 'layers>,
) -> WarpPatchSet {
    finish_single_asset_with_policy(asset, plan, None, false, ctx)
}

pub(super) fn finish_single_asset_with_policy<'layers>(
    asset: &'layers RasterAsset,
    plan: PreparedAssetPlan,
    min_level: Option<u8>,
    enforce_basemap_hold: bool,
    ctx: &mut LayerFrameCtx<'_, 'layers>,
) -> WarpPatchSet {
    let segments = level_segments(
        asset.geo().frame(),
        plan.img_w,
        plan.img_h,
        plan.target_level,
    );
    let effective_hold = ctx.effective_basemap_hold(
        enforce_basemap_hold,
        std::iter::once(asset.meta().stream_key()),
    );
    let max_carrier_level = effective_hold
        .then(|| basemap_hold_max_carrier_level(plan.target_level, asset.meta().max_level()));
    let patches = build_draw_patches_with_policy(
        asset,
        plan.img_w,
        plan.img_h,
        plan.target_level,
        &plan.target_cells,
        min_level,
        max_carrier_level,
        ctx.gpu_cache,
        ctx.carrier_keys,
    );

    if !plan.target_cells.is_empty() {
        ctx.scheduled_work.push(ScheduledAssetWork {
            asset,
            ladder_cells: plan.ladder_cells,
            is_prefetch: false,
        });
    }

    WarpPatchSet {
        frame: Arc::clone(asset.geo().frame()),
        image_width: plan.img_w,
        image_height: plan.img_h,
        segments,
        patches,
    }
}

/// Band input slice finished uniformly into single-piece or multi-geocell
/// [`DrawScratchBand`]s by [`finish_band_epoch`].
#[derive(Clone, Copy)]
pub(super) enum BandEpochSource<'layers> {
    Assets(&'layers [RasterAsset]),
    Operands(&'layers [BandMathBand]),
}

fn make_overlay_patch(
    asset: &RasterAsset,
    img_size: (u32, u32),
    target_level: u8,
    cell: (u32, u32),
    carrier_key: TileKey,
    gpu_tile: Arc<crate::gpu_tiles::GpuTile>,
) -> DrawOverlayPatch {
    let (img_w, img_h) = img_size;
    let (x, y) = cell;
    let cell_rect = cell_image_rect(x, y, u32::from(target_level), img_w, img_h);
    let uv_rect = cell_uv_rect(
        cell_rect,
        &carrier_key,
        CarrierLayout {
            width: gpu_tile.width,
            height: gpu_tile.height,
            valid_w: gpu_tile.valid_w,
            valid_h: gpu_tile.valid_h,
            gutter: gpu_tile.gutter,
        },
    );
    DrawOverlayPatch {
        mesh_key: OverlayMeshKey {
            source: asset.source_id(),
            relaid: asset.geo().relaid(),
            level: target_level,
            x,
            y,
            layout: OverlayVertexLayout::Standard,
        },
        cell_rect,
        uv_rect,
        carrier_level: carrier_key.level,
        texture: gpu_tile,
    }
}

fn finish_scaled_piece_patches<'layers>(
    asset: &'layers RasterAsset,
    plan: &PreparedAssetPlan,
    extra_scale: f64,
    min_level: Option<u8>,
    max_carrier_level: Option<u8>,
    ctx: &mut LayerFrameCtx<'_, 'layers>,
) -> Option<DrawScaledPatchSet> {
    let segments = level_segments(
        asset.geo().frame(),
        plan.img_w,
        plan.img_h,
        plan.target_level,
    );
    let patches = build_draw_patches_with_policy(
        asset,
        plan.img_w,
        plan.img_h,
        plan.target_level,
        &plan.target_cells,
        min_level,
        max_carrier_level,
        ctx.gpu_cache,
        ctx.carrier_keys,
    );
    if patches.is_empty() {
        return None;
    }
    let (scale, offset) = asset.band_scale_offset();
    Some(DrawScaledPatchSet {
        warp: WarpPatchSet {
            frame: Arc::clone(asset.geo().frame()),
            image_width: plan.img_w,
            image_height: plan.img_h,
            segments,
            patches,
        },
        scale: (scale * extra_scale) as f32,
        offset: (offset * extra_scale) as f32,
        nodata_u16: asset.scientific_nodata_u16(),
    })
}

pub(super) fn finish_band_epoch<'layers>(
    source: BandEpochSource<'layers>,
    qa: Option<&'layers RasterAsset>,
    style: &BandMathStyle,
    band_plans: Vec<PreparedBandPlan>,
    qa_plan: Option<PreparedAssetPlan>,
    ctx: &mut LayerFrameCtx<'_, 'layers>,
) -> (DrawBandEpoch, bool) {
    finish_band_epoch_with_policy(
        source,
        qa,
        style,
        band_plans,
        qa_plan,
        BandEpochSyncPolicy::default(),
        ctx,
    )
}

pub(super) fn finish_band_epoch_with_policy<'layers>(
    source: BandEpochSource<'layers>,
    qa: Option<&'layers RasterAsset>,
    style: &BandMathStyle,
    band_plans: Vec<PreparedBandPlan>,
    qa_plan: Option<PreparedAssetPlan>,
    policy: BandEpochSyncPolicy,
    ctx: &mut LayerFrameCtx<'_, 'layers>,
) -> (DrawBandEpoch, bool) {
    let band_count = match source {
        BandEpochSource::Assets(a) => a.len(),
        BandEpochSource::Operands(b) => b.len(),
    };

    // Resolve all band pieces and unconditionally schedule missing tile work
    // first so carrier synchronization or basemap hold never stalls downloads.
    let mut resolved_bands: Vec<Vec<(&'layers RasterAsset, PreparedAssetPlan, f64)>> =
        Vec::with_capacity(band_count);
    for (idx, plan) in band_plans.into_iter().enumerate() {
        let mut resolved_pieces = Vec::with_capacity(plan.pieces.len());
        for (coord_opt, mut asset_plan) in plan.pieces {
            let resolved: Option<(&'layers RasterAsset, f64)> = match (source, coord_opt) {
                (BandEpochSource::Assets(assets), None) => assets.get(idx).map(|a| (a, 1.0)),
                (BandEpochSource::Operands(operands), coord) => {
                    operands.get(idx).and_then(|b| match (&b.operand, coord) {
                        (BandMathOperand::Asset(a), None) => Some((a.as_ref(), b.value_scale)),
                        (BandMathOperand::DemMosaic(dm), Some(c)) => dm
                            .open_asset(c)
                            .map(|a| (a, a.vertical_to_metres() * b.value_scale)),
                        _ => None,
                    })
                }
                _ => None,
            };
            if let Some((asset, extra_scale)) = resolved {
                if !asset_plan.target_cells.is_empty() {
                    ctx.scheduled_work.push(ScheduledAssetWork {
                        asset,
                        ladder_cells: std::mem::take(&mut asset_plan.ladder_cells),
                        is_prefetch: false,
                    });
                }
                resolved_pieces.push((asset, asset_plan, extra_scale));
            }
        }
        resolved_bands.push(resolved_pieces);
    }

    let scene_streams = resolved_bands
        .iter()
        .flat_map(|pieces| pieces.iter().map(|(a, _, _)| a.meta().stream_key()))
        .chain(qa.map(|q| q.meta().stream_key()));
    let effective_hold = ctx.effective_basemap_hold(policy.enforce_basemap_hold, scene_streams);

    let draw_qa = if let (Some(qa_asset), Some(qa_plan)) = (qa, qa_plan) {
        let nodata_value = qa_gpu_nodata_value(qa_asset, style.qa_schema(), style.qa_mask_bits());
        let warp = finish_single_asset_with_policy(qa_asset, qa_plan, None, effective_hold, ctx);
        (!warp.is_empty()).then(|| DrawScratchMask { warp, nodata_value })
    } else {
        None
    };

    let has_all_bands = band_count > 0
        && resolved_bands.len() == band_count
        && resolved_bands.iter().all(|p| !p.is_empty());
    if !has_all_bands {
        return (
            DrawBandEpoch {
                bands: Vec::new(),
                qa: draw_qa,
            },
            false,
        );
    }

    // Touch & protect every band's finest cached carriers upfront so fine tiles
    // that landed early cannot be evicted while slower sibling bands catch up.
    for pieces in &resolved_bands {
        for (asset, plan, _) in pieces {
            for &(x, y) in &plan.target_cells {
                let want_key = asset.meta().tile_key(plan.target_level, x, y);
                if let Some((fine_key, _)) = ctx.gpu_cache.find_carrier(&want_key) {
                    ctx.carrier_keys.insert(fine_key);
                }
            }
        }
    }

    let is_single_piece_all = band_count >= 2
        && resolved_bands
            .iter()
            .all(|p| p.len() == 1 && p[0].1.img_w > 0 && p[0].1.img_h > 0);
    let all_same_frame = is_single_piece_all
        && resolved_bands[1..].iter().all(|p| {
            frames_match_normalized_uv(resolved_bands[0][0].0.geo().frame(), p[0].0.geo().frame())
        });
    let is_cogrid = all_same_frame
        && resolved_bands[1..].iter().all(|p| {
            let p0 = &resolved_bands[0][0].1;
            let pi = &p[0].1;
            pi.img_w == p0.img_w
                && pi.img_h == p0.img_h
                && pi.target_level == p0.target_level
                && pi.target_cells == p0.target_cells
        });

    let mut draw_bands = Vec::with_capacity(band_count);
    let mut all_have_patches = true;

    if is_cogrid {
        let target_cells = &resolved_bands[0][0].1.target_cells;
        let target_level = resolved_bands[0][0].1.target_level;
        let mut per_band_patches: Vec<Vec<DrawOverlayPatch>> = (0..band_count)
            .map(|_| Vec::with_capacity(target_cells.len()))
            .collect();

        for &(x, y) in target_cells {
            let mut sync_delta = policy.min_delta.unwrap_or(0);
            let mut synced = true;
            for _ in 0..=16 {
                let mut max_delta = sync_delta;
                let mut ok = true;
                for pieces in &resolved_bands {
                    let (asset, plan, _) = &pieces[0];
                    let want_key = asset.meta().tile_key(target_level, x, y);
                    let min_lvl = target_level.saturating_add(sync_delta);
                    let Some(start_key) = ancestor_at_least_level(want_key, min_lvl) else {
                        ok = false;
                        break;
                    };
                    let Some(found_lvl) = ctx.gpu_cache.carrier_level(&start_key) else {
                        ok = false;
                        break;
                    };
                    max_delta = max_delta.max(found_lvl.saturating_sub(plan.target_level));
                }
                if !ok {
                    synced = false;
                    break;
                }
                if max_delta <= sync_delta {
                    break;
                }
                sync_delta = max_delta;
            }
            if !synced {
                continue;
            }
            let synced_level = target_level.saturating_add(sync_delta);
            if effective_hold
                && resolved_bands.iter().any(|pieces| {
                    let asset = pieces[0].0;
                    synced_level
                        > basemap_hold_max_carrier_level(target_level, asset.meta().max_level())
                })
            {
                continue;
            }

            let mut cell_resolved = Vec::with_capacity(band_count);
            for pieces in &resolved_bands {
                let asset = pieces[0].0;
                let want_key = asset.meta().tile_key(target_level, x, y);
                let Some(start_key) = ancestor_at_least_level(want_key, synced_level) else {
                    cell_resolved.clear();
                    break;
                };
                let Some((carrier_key, gpu_tile)) = ctx.gpu_cache.find_carrier(&start_key) else {
                    cell_resolved.clear();
                    break;
                };
                if carrier_key.level != synced_level {
                    cell_resolved.clear();
                    break;
                }
                cell_resolved.push((carrier_key, gpu_tile));
            }
            if cell_resolved.len() != band_count {
                continue;
            }
            for (b_idx, (carrier_key, gpu_tile)) in cell_resolved.into_iter().enumerate() {
                let (asset, plan, _) = &resolved_bands[b_idx][0];
                ctx.carrier_keys.insert(carrier_key);
                per_band_patches[b_idx].push(make_overlay_patch(
                    asset,
                    (plan.img_w, plan.img_h),
                    target_level,
                    (x, y),
                    carrier_key,
                    gpu_tile,
                ));
            }
        }

        push_single_piece_draw_bands(
            &resolved_bands,
            per_band_patches,
            &mut draw_bands,
            &mut all_have_patches,
        );
    } else if all_same_frame {
        let per_band_patches = build_same_frame_mixed_gsd_patches(
            &resolved_bands,
            policy.min_delta.unwrap_or(0),
            effective_hold,
            ctx,
        );
        push_single_piece_draw_bands(
            &resolved_bands,
            per_band_patches,
            &mut draw_bands,
            &mut all_have_patches,
        );
    } else {
        let mut sync_delta = policy.min_delta.unwrap_or(0);
        let mut synced = true;
        if band_count >= 2 {
            for _ in 0..=16 {
                let mut max_delta = sync_delta;
                let mut all_bands_covered = true;
                for pieces in &resolved_bands {
                    let mut band_has_any = false;
                    for (asset, plan, _) in pieces {
                        let min_lvl = plan
                            .target_level
                            .saturating_add(sync_delta)
                            .min(asset.meta().max_level());
                        let hold_max = effective_hold.then(|| {
                            basemap_hold_max_carrier_level(
                                plan.target_level,
                                asset.meta().max_level(),
                            )
                        });
                        for &(x, y) in &plan.target_cells {
                            let want_key = asset.meta().tile_key(plan.target_level, x, y);
                            if let Some(start_key) = ancestor_at_least_level(want_key, min_lvl)
                                && let Some(found_lvl) = ctx.gpu_cache.carrier_level(&start_key)
                            {
                                // Ignore coarse cells exceeding the basemap hold floor so a
                                // single apex-only edge cell never drags `sync_delta` up and
                                // blanks already-sharp interior cells.
                                if hold_max.is_some_and(|max_lvl| found_lvl > max_lvl) {
                                    continue;
                                }
                                band_has_any = true;
                                max_delta =
                                    max_delta.max(found_lvl.saturating_sub(plan.target_level));
                            }
                        }
                    }
                    if !band_has_any {
                        all_bands_covered = false;
                        break;
                    }
                }
                if !all_bands_covered {
                    synced = false;
                    break;
                }
                if max_delta <= sync_delta {
                    break;
                }
                sync_delta = max_delta;
            }
        }

        if !synced {
            all_have_patches = false;
            draw_bands = (0..band_count)
                .map(|_| DrawScratchBand::from_pieces(Vec::new()))
                .collect();
        } else {
            let mut min_emitted_delta: Option<u8> = None;
            let mut max_emitted_delta: Option<u8> = None;
            for pieces in &resolved_bands {
                let mut out_pieces = Vec::with_capacity(pieces.len());
                for (asset, plan, extra_scale) in pieces {
                    let min_level = (sync_delta > 0).then(|| {
                        plan.target_level
                            .saturating_add(sync_delta)
                            .min(asset.meta().max_level())
                    });
                    let max_carrier_level = effective_hold.then(|| {
                        basemap_hold_max_carrier_level(plan.target_level, asset.meta().max_level())
                    });
                    if let Some(piece) = finish_scaled_piece_patches(
                        asset,
                        plan,
                        *extra_scale,
                        min_level,
                        max_carrier_level,
                        ctx,
                    ) {
                        for patch in &piece.warp.patches {
                            let d = patch.carrier_level.saturating_sub(plan.target_level);
                            min_emitted_delta = Some(min_emitted_delta.map_or(d, |cur| cur.min(d)));
                            max_emitted_delta = Some(max_emitted_delta.map_or(d, |cur| cur.max(d)));
                        }
                        out_pieces.push(piece);
                    }
                }
                if out_pieces.is_empty() {
                    all_have_patches = false;
                }
                draw_bands.push(DrawScratchBand::from_pieces(out_pieces));
            }
            if band_count >= 2
                && let (Some(lo), Some(hi)) = (min_emitted_delta, max_emitted_delta)
                && hi.saturating_sub(lo) > 1
            {
                all_have_patches = false;
            }
        }
    }

    // QA mask readiness gate: never render an unmasked cloudy scene over a
    // clean fallback scene while its attached QA mask (`SCL.tif` / `QA_PIXEL`)
    // has not yet uploaded at least one carrier tile passing the floor.
    if qa.is_some() && style.qa_mask_enabled() && draw_qa.is_none() {
        all_have_patches = false;
    }
    (
        DrawBandEpoch {
            bands: draw_bands,
            qa: draw_qa,
        },
        all_have_patches,
    )
}

fn frames_match_normalized_uv(a: &Frame, b: &Frame) -> bool {
    if a == b {
        return true;
    }
    let Some(m) = a.fraction_affine_to(b) else {
        return false;
    };
    const EPS: f64 = 1e-6;
    (m[0] - 1.0).abs() <= EPS
        && m[1].abs() <= EPS
        && m[2].abs() <= EPS
        && m[3].abs() <= EPS
        && (m[4] - 1.0).abs() <= EPS
        && m[5].abs() <= EPS
}

#[derive(Clone, Copy)]
struct CellRange {
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
}

#[derive(Default)]
struct CoarseBandCells {
    order: Vec<(u32, u32)>,
    deltas: HashMap<(u32, u32), u8>,
}

/// Project a cell on `src_plan` into the overlapping inclusive cell range on a
/// same-frame `dst_plan` via normalized `[0, 1]^2` UV coordinates (exact 1-to-1
/// or 2-to-1 / 6-to-1 mapping for Sentinel-2 10 m / 20 m / 60 m MGRS bands).
fn project_cell_to_band(
    src_cell: (u32, u32),
    src_plan: &PreparedAssetPlan,
    dst_plan: &PreparedAssetPlan,
) -> CellRange {
    let rect = cell_image_rect(
        src_cell.0,
        src_cell.1,
        u32::from(src_plan.target_level),
        src_plan.img_w,
        src_plan.img_h,
    );
    let u0 = rect[0] / f64::from(src_plan.img_w);
    let v0 = rect[1] / f64::from(src_plan.img_h);
    let u1 = rect[2] / f64::from(src_plan.img_w);
    let v1 = rect[3] / f64::from(src_plan.img_h);
    // Shrink slightly inward so shared tile edges never bleed into adjacent coarse cells.
    let eps_u = (u1 - u0) * 1e-6;
    let eps_v = (v1 - v0) * 1e-6;
    let u_lo = (u0 + eps_u).clamp(0.0, 1.0);
    let u_hi = (u1 - eps_u).max(u_lo).clamp(0.0, 1.0);
    let v_lo = (v0 + eps_v).clamp(0.0, 1.0);
    let v_hi = (v1 - eps_v).max(v_lo).clamp(0.0, 1.0);

    let dst_px =
        f64::from(RASTER_TILE_SIZE) * (1u64 << u32::from(dst_plan.target_level).min(62)) as f64;
    let max_x =
        grid_dim(level_size(dst_plan.img_w, u32::from(dst_plan.target_level))).saturating_sub(1);
    let max_y =
        grid_dim(level_size(dst_plan.img_h, u32::from(dst_plan.target_level))).saturating_sub(1);

    let map_coord = |frac: f64, dim: u32, max_idx: u32| -> u32 {
        let idx = ((frac * f64::from(dim)) / dst_px).floor();
        if !idx.is_finite() || idx <= 0.0 {
            0
        } else {
            (idx as u32).min(max_idx)
        }
    };
    let x0 = map_coord(u_lo, dst_plan.img_w, max_x);
    let x1 = map_coord(u_hi, dst_plan.img_w, max_x).max(x0);
    let y0 = map_coord(v_lo, dst_plan.img_h, max_y);
    let y1 = map_coord(v_hi, dst_plan.img_h, max_y).max(y0);
    CellRange { x0, y0, x1, y1 }
}

/// Converge a synchronized coarseness delta (`carrier_level - target_level`)
/// across all bands covering one fine reference cell, enforcing the per-band
/// basemap hold ceiling and `<= 1` octave delta spread.
fn resolve_same_frame_cell_sync(
    resolved_bands: &[Vec<(&RasterAsset, PreparedAssetPlan, f64)>],
    projected: &[CellRange],
    initial_min_delta: u8,
    effective_hold: bool,
    gpu_cache: &GpuTileCache,
) -> Option<u8> {
    let mut sync_delta = initial_min_delta;
    for _ in 0..=16 {
        let mut max_delta = sync_delta;
        for (pieces, &range) in resolved_bands.iter().zip(projected) {
            let (asset, plan, _) = &pieces[0];
            let min_lvl = plan
                .target_level
                .saturating_add(sync_delta)
                .min(asset.meta().max_level());
            for cy in range.y0..=range.y1 {
                for cx in range.x0..=range.x1 {
                    let want_key = asset.meta().tile_key(plan.target_level, cx, cy);
                    let start_key = ancestor_at_least_level(want_key, min_lvl)?;
                    let found_lvl = gpu_cache.carrier_level(&start_key)?;
                    max_delta = max_delta.max(found_lvl.saturating_sub(plan.target_level));
                }
            }
        }
        if max_delta <= sync_delta {
            break;
        }
        sync_delta = max_delta;
    }

    let mut min_actual: Option<u8> = None;
    let mut max_actual: Option<u8> = None;
    for (pieces, &range) in resolved_bands.iter().zip(projected) {
        let (asset, plan, _) = &pieces[0];
        let max_level = asset.meta().max_level();
        let min_lvl = plan.target_level.saturating_add(sync_delta).min(max_level);
        let hold_max =
            effective_hold.then(|| basemap_hold_max_carrier_level(plan.target_level, max_level));
        for cy in range.y0..=range.y1 {
            for cx in range.x0..=range.x1 {
                let want_key = asset.meta().tile_key(plan.target_level, cx, cy);
                let start_key = ancestor_at_least_level(want_key, min_lvl)?;
                let found_lvl = gpu_cache.carrier_level(&start_key)?;
                if hold_max.is_some_and(|max_lvl| found_lvl > max_lvl) {
                    return None;
                }
                let actual_delta = found_lvl.saturating_sub(plan.target_level);
                min_actual = Some(min_actual.map_or(actual_delta, |cur| cur.min(actual_delta)));
                max_actual = Some(max_actual.map_or(actual_delta, |cur| cur.max(actual_delta)));
            }
        }
    }
    let (lo, hi) = (min_actual?, max_actual?);
    (hi.saturating_sub(lo) <= 1).then_some(sync_delta)
}

/// Per-cell carrier synchronization across same-frame mixed-GSD bands (e.g.
/// Sentinel-2 `10 m` + `20 m` / `60 m` recipes `NDMI`, `NBR`, `SWIR`, `NDSI`,
/// `NDRE`), withholding only cells lacking a synced carrier passing hold.
fn build_same_frame_mixed_gsd_patches<'layers>(
    resolved_bands: &[Vec<(&'layers RasterAsset, PreparedAssetPlan, f64)>],
    min_delta: u8,
    effective_hold: bool,
    ctx: &mut LayerFrameCtx<'_, 'layers>,
) -> Vec<Vec<DrawOverlayPatch>> {
    struct SyncedRefCell {
        cell: (u32, u32),
        sync_delta: u8,
        projected: Vec<CellRange>,
        active: bool,
    }

    let band_count = resolved_bands.len();
    let ref_idx = resolved_bands
        .iter()
        .enumerate()
        .max_by_key(|(_, pieces)| {
            let plan = &pieces[0].1;
            let lw = level_size(plan.img_w, u32::from(plan.target_level));
            let lh = level_size(plan.img_h, u32::from(plan.target_level));
            (lw.max(lh), plan.img_w.max(plan.img_h))
        })
        .map_or(0, |(idx, _)| idx);

    let ref_plan = &resolved_bands[ref_idx][0].1;
    let mut surviving: Vec<SyncedRefCell> = Vec::with_capacity(ref_plan.target_cells.len());
    for &(rx, ry) in &ref_plan.target_cells {
        let projected: Vec<CellRange> = resolved_bands
            .iter()
            .enumerate()
            .map(|(b, pieces)| {
                if b == ref_idx {
                    CellRange {
                        x0: rx,
                        y0: ry,
                        x1: rx,
                        y1: ry,
                    }
                } else {
                    project_cell_to_band((rx, ry), ref_plan, &pieces[0].1)
                }
            })
            .collect();
        if let Some(sync_delta) = resolve_same_frame_cell_sync(
            resolved_bands,
            &projected,
            min_delta,
            effective_hold,
            ctx.gpu_cache,
        ) {
            surviving.push(SyncedRefCell {
                cell: (rx, ry),
                sync_delta,
                projected,
                active: true,
            });
        }
    }

    // Reconcile coarse cells covered by multiple surviving fine cells with
    // differing `sync_delta` (> 1 octave apart): lift the sibling fine cells
    // together if all can cleanly clamp to `max_delta`; otherwise preserve the
    // already-sharp fine cells at `min_delta` and withhold only the slower
    // conflicting fine cells so missing intermediate rungs never blank sharp
    // interior cells.
    for b in 0..band_count {
        if b == ref_idx {
            continue;
        }
        let mut coarse_groups: HashMap<(u32, u32), Vec<usize>> = HashMap::new();
        for (idx, entry) in surviving.iter().enumerate() {
            if !entry.active {
                continue;
            }
            let range = entry.projected[b];
            for cy in range.y0..=range.y1 {
                for cx in range.x0..=range.x1 {
                    coarse_groups.entry((cx, cy)).or_default().push(idx);
                }
            }
        }
        for indices in coarse_groups.values() {
            let mut min_d = u8::MAX;
            let mut max_d = 0u8;
            for &idx in indices {
                if surviving[idx].active {
                    min_d = min_d.min(surviving[idx].sync_delta);
                    max_d = max_d.max(surviving[idx].sync_delta);
                }
            }
            if min_d == u8::MAX || max_d.saturating_sub(min_d) <= 1 {
                continue;
            }
            let lifted: Option<Vec<(usize, u8)>> = indices
                .iter()
                .filter(|&&idx| surviving[idx].active)
                .map(|&idx| {
                    let d = resolve_same_frame_cell_sync(
                        resolved_bands,
                        &surviving[idx].projected,
                        max_d,
                        effective_hold,
                        ctx.gpu_cache,
                    )?;
                    Some((idx, d))
                })
                .collect();
            let can_lift = lifted.as_ref().is_some_and(|pairs| {
                let lo = pairs.iter().map(|&(_, d)| d).min().unwrap_or(0);
                let hi = pairs.iter().map(|&(_, d)| d).max().unwrap_or(0);
                hi.saturating_sub(lo) <= 1
            });
            if can_lift && let Some(pairs) = lifted {
                for (idx, d) in pairs {
                    surviving[idx].sync_delta = d;
                }
            } else {
                for &idx in indices {
                    if surviving[idx].active && surviving[idx].sync_delta > min_d.saturating_add(1)
                    {
                        surviving[idx].active = false;
                    }
                }
            }
        }
    }

    let mut per_band_patches: Vec<Vec<DrawOverlayPatch>> = resolved_bands
        .iter()
        .map(|pieces| Vec::with_capacity(pieces[0].1.target_cells.len()))
        .collect();
    let mut coarse_cell_deltas: Vec<CoarseBandCells> = (0..band_count)
        .map(|_| CoarseBandCells::default())
        .collect();

    for entry in &surviving {
        if !entry.active {
            continue;
        }
        let (ref_asset, ref_plan, _) = &resolved_bands[ref_idx][0];
        let ref_min_lvl = ref_plan
            .target_level
            .saturating_add(entry.sync_delta)
            .min(ref_asset.meta().max_level());
        let ref_want = ref_asset
            .meta()
            .tile_key(ref_plan.target_level, entry.cell.0, entry.cell.1);
        let Some(ref_start) = ancestor_at_least_level(ref_want, ref_min_lvl) else {
            continue;
        };
        let Some((ref_carrier, ref_tile)) = ctx.gpu_cache.find_carrier(&ref_start) else {
            continue;
        };
        ctx.carrier_keys.insert(ref_carrier);
        per_band_patches[ref_idx].push(make_overlay_patch(
            ref_asset,
            (ref_plan.img_w, ref_plan.img_h),
            ref_plan.target_level,
            entry.cell,
            ref_carrier,
            ref_tile,
        ));

        for (b, &range) in entry.projected.iter().enumerate() {
            if b == ref_idx {
                continue;
            }
            let coarse = &mut coarse_cell_deltas[b];
            for cy in range.y0..=range.y1 {
                for cx in range.x0..=range.x1 {
                    coarse
                        .deltas
                        .entry((cx, cy))
                        .and_modify(|cur| *cur = (*cur).min(entry.sync_delta))
                        .or_insert_with(|| {
                            coarse.order.push((cx, cy));
                            entry.sync_delta
                        });
                }
            }
        }
    }

    for (b, coarse) in coarse_cell_deltas.into_iter().enumerate() {
        if b == ref_idx {
            continue;
        }
        let (asset, plan, _) = &resolved_bands[b][0];
        let max_level = asset.meta().max_level();
        for (cx, cy) in coarse.order {
            let Some(&delta) = coarse.deltas.get(&(cx, cy)) else {
                continue;
            };
            let min_lvl = plan.target_level.saturating_add(delta).min(max_level);
            let want = asset.meta().tile_key(plan.target_level, cx, cy);
            let Some(start_key) = ancestor_at_least_level(want, min_lvl) else {
                continue;
            };
            let Some((carrier_key, gpu_tile)) = ctx.gpu_cache.find_carrier(&start_key) else {
                continue;
            };
            ctx.carrier_keys.insert(carrier_key);
            per_band_patches[b].push(make_overlay_patch(
                asset,
                (plan.img_w, plan.img_h),
                plan.target_level,
                (cx, cy),
                carrier_key,
                gpu_tile,
            ));
        }
    }

    per_band_patches
}

fn push_single_piece_draw_bands(
    resolved_bands: &[Vec<(&RasterAsset, PreparedAssetPlan, f64)>],
    per_band_patches: Vec<Vec<DrawOverlayPatch>>,
    draw_bands: &mut Vec<DrawScratchBand>,
    all_have_patches: &mut bool,
) {
    for (pieces, patches) in resolved_bands.iter().zip(per_band_patches) {
        let (asset, plan, extra_scale) = &pieces[0];
        if patches.is_empty() {
            *all_have_patches = false;
            draw_bands.push(DrawScratchBand::from_pieces(Vec::new()));
        } else {
            let segments = level_segments(
                asset.geo().frame(),
                plan.img_w,
                plan.img_h,
                plan.target_level,
            );
            let (scale, offset) = asset.band_scale_offset();
            draw_bands.push(DrawScratchBand::from_pieces(vec![DrawScaledPatchSet {
                warp: WarpPatchSet {
                    frame: Arc::clone(asset.geo().frame()),
                    image_width: plan.img_w,
                    image_height: plan.img_h,
                    segments,
                    patches,
                },
                scale: (scale * extra_scale) as f32,
                offset: (offset * extra_scale) as f32,
                nodata_u16: asset.scientific_nodata_u16(),
            }]));
        }
    }
}

pub(super) fn band_source_is_srgb_u8(source: BandEpochSource<'_>, style: &BandMathStyle) -> bool {
    if style.is_scalar() {
        return false;
    }
    match source {
        BandEpochSource::Assets(assets) => {
            assets.len() >= 3
                && assets[..3]
                    .iter()
                    .all(RasterAsset::is_unscaled_u8_srgb_band)
        }
        BandEpochSource::Operands(operands) => {
            operands.len() >= 3
                && operands[..3].iter().all(|b| {
                    b.as_asset()
                        .is_some_and(RasterAsset::is_unscaled_u8_srgb_band)
                })
        }
    }
}

pub(super) fn build_direct_draw_layer(
    layer_id: u64,
    opacity: f32,
    asset: &RasterAsset,
    style: &LayerStyle,
    mut warp: WarpPatchSet,
) -> Option<DrawOverlayLayer> {
    if warp.is_empty() {
        return None;
    }
    let track = build_draw_track(asset, style);
    if matches!(track, DrawOverlayTrack::Relief(_)) {
        for patch in &mut warp.patches {
            patch.mesh_key.layout = OverlayVertexLayout::Relief;
        }
    }
    Some(DrawOverlayLayer {
        layer_id,
        opacity,
        content: DrawOverlayContent::Direct { track, warp },
    })
}

fn build_band_math_layer(
    style: &BandMathStyle,
    rgb_input_is_srgb: bool,
    epochs: Vec<DrawBandEpoch>,
) -> DrawBandMathLayer {
    DrawBandMathLayer {
        mode: style.draw_mode(),
        colormap: style.colormap(),
        invert_colormap: style.invert_colormap(),
        stretch_min: style.stretch_min() as f32,
        stretch_max: style.stretch_max() as f32,
        rgb_min: style.rgb_min().map(|v| v as f32),
        rgb_max: style.rgb_max().map(|v| v as f32),
        rgb_gamma: style.rgb_gamma(),
        rgb_input_is_srgb,
        qa_mask: style.draw_qa_mask(),
        epochs,
    }
}

pub(super) fn build_band_math_content(
    style: &BandMathStyle,
    rgb_input_is_srgb: bool,
    epochs: Vec<DrawBandEpoch>,
) -> Option<DrawOverlayContent> {
    (!epochs.is_empty()).then(|| {
        DrawOverlayContent::BandMath(Box::new(build_band_math_layer(
            style,
            rgb_input_is_srgb,
            epochs,
        )))
    })
}

pub(super) fn build_band_math_draw_layer(
    layer_id: u64,
    opacity: f32,
    style: &BandMathStyle,
    rgb_input_is_srgb: bool,
    epoch: DrawBandEpoch,
) -> DrawOverlayLayer {
    DrawOverlayLayer {
        layer_id,
        opacity,
        content: DrawOverlayContent::BandMath(Box::new(build_band_math_layer(
            style,
            rgb_input_is_srgb,
            vec![epoch],
        ))),
    }
}

/// Phase 1: compute visible target + ladder rungs and update `wanted` for all
/// active assets of `layer` (clearing `wanted` on inactive layers or disabled
/// QA masks) before the frame-wide unioned reconcile runs.
pub(super) fn prepare_layer_wanted(
    layer: &mut OverlayLayer,
    ctx: &PrepareFrameCtx<'_>,
) -> Option<PreparedLayerPlan> {
    if !layer.is_active() {
        layer.clear_wanted();
        return None;
    }

    match layer.kind_mut() {
        LayerKind::SingleRaster {
            asset, local_lens, ..
        } => match local_lens.as_deref_mut() {
            Some(lens) => {
                asset.clear_wanted();
                let bands = lens
                    .band_assets_mut()
                    .iter_mut()
                    .map(|b| PreparedBandPlan::single(prepare_single_asset_with_cap(b, ctx, None)))
                    .collect();
                Some(PreparedLayerPlan::Leaf(PreparedEpochPlan::BandMath {
                    bands,
                    qa: None,
                }))
            }
            None => Some(PreparedLayerPlan::Leaf(PreparedEpochPlan::Single(
                prepare_single_asset_with_cap(asset, ctx, None),
            ))),
        },
        LayerKind::BandMath(bm) => {
            let qa_enabled = bm.style.qa_mask_enabled();
            let bands = bm
                .bands
                .iter_mut()
                .map(|b| match &mut b.operand {
                    BandMathOperand::Asset(asset) => {
                        PreparedBandPlan::single(prepare_single_asset_with_cap(asset, ctx, None))
                    }
                    BandMathOperand::DemMosaic(dm) => {
                        PreparedBandPlan::geocells(prepare_dem_mosaic_layer(dm, ctx))
                    }
                })
                .collect();
            let qa = if let Some(qa_asset) = bm.qa.as_mut() {
                if qa_enabled {
                    Some(prepare_single_asset_with_cap(qa_asset, ctx, None))
                } else {
                    qa_asset.clear_wanted();
                    None
                }
            } else {
                None
            };
            Some(PreparedLayerPlan::Leaf(PreparedEpochPlan::BandMath {
                bands,
                qa,
            }))
        }
        LayerKind::Timeline(tl) => Some(prepare_timeline_layer(tl, ctx)),
        LayerKind::DemMosaic(dm) => Some(PreparedLayerPlan::DemMosaic(prepare_dem_mosaic_layer(
            dm, ctx,
        ))),
        LayerKind::CatalogMosaic(cm) => Some(PreparedLayerPlan::CatalogMosaic(
            prepare_catalog_mosaic_layer(cm, ctx),
        )),
    }
}

/// Phase 3: build the immutable [`DrawOverlayLayer`] from cached carrier tiles
/// and record missing-tile scheduling work for frame-wide two-sweep round-robin
/// dispatch.
pub(super) fn finish_scheduled_layer<'layers>(
    layer: &'layers OverlayLayer,
    plan: PreparedLayerPlan,
    ctx: &mut LayerFrameCtx<'_, 'layers>,
) -> Option<DrawOverlayLayer> {
    let layer_id = layer.id().raw();
    let opacity = layer.opacity();
    match (layer.kind(), plan) {
        (
            LayerKind::SingleRaster {
                asset,
                style,
                local_lens: None,
                ..
            },
            PreparedLayerPlan::Leaf(PreparedEpochPlan::Single(asset_plan)),
        ) => {
            let warp = finish_single_asset(asset, asset_plan, ctx);
            build_direct_draw_layer(layer_id, opacity, asset, style, warp)
        }
        (
            LayerKind::SingleRaster {
                local_lens: Some(lens),
                ..
            },
            PreparedLayerPlan::Leaf(PreparedEpochPlan::BandMath { bands, qa }),
        ) => {
            let source = BandEpochSource::Assets(lens.band_assets());
            let rgb_input_is_srgb = band_source_is_srgb_u8(source, lens.style());
            let (epoch, all_ready) = finish_band_epoch(source, None, lens.style(), bands, qa, ctx);
            all_ready.then(|| {
                build_band_math_draw_layer(
                    layer_id,
                    opacity,
                    lens.style(),
                    rgb_input_is_srgb,
                    epoch,
                )
            })
        }
        (
            LayerKind::BandMath(bm),
            PreparedLayerPlan::Leaf(PreparedEpochPlan::BandMath { bands, qa }),
        ) => {
            let source = BandEpochSource::Operands(&bm.bands);
            let rgb_input_is_srgb = band_source_is_srgb_u8(source, &bm.style);
            let (epoch, all_ready) =
                finish_band_epoch(source, bm.qa.as_ref(), &bm.style, bands, qa, ctx);
            // Only emit a BandMath draw once every required input band has at
            // least one cached carrier tile so we avoid allocating scratch
            // targets for all-NaN frames while bands are still opening/streaming.
            all_ready.then(|| {
                build_band_math_draw_layer(layer_id, opacity, &bm.style, rgb_input_is_srgb, epoch)
            })
        }
        (
            LayerKind::Timeline(tl),
            PreparedLayerPlan::Timeline {
                active,
                ref_epoch,
                prefetch,
            },
        ) => finish_timeline_layer(layer, tl, active, ref_epoch, prefetch, ctx),
        (LayerKind::DemMosaic(dm), PreparedLayerPlan::DemMosaic(plans)) => {
            finish_dem_mosaic_layer(layer_id, opacity, dm, plans, ctx)
        }
        (LayerKind::CatalogMosaic(cm), PreparedLayerPlan::CatalogMosaic(plan)) => {
            finish_catalog_mosaic_layer(layer_id, opacity, cm, plan, ctx)
        }
        _ => None,
    }
}

fn update_wanted(
    asset: &mut RasterAsset,
    img_w: u32,
    img_h: u32,
    ladder_cells: &[(u8, Vec<(u32, u32)>)],
) {
    let max_level = asset.meta().max_level();
    // Populate `wanted` with apex root tiles AND visible cells across ALL
    // ladder rungs so `PendingUploads` never prunes intermediate coarse rungs
    // during progressive refinement.
    let top_w = grid_dim(level_size(img_w, u32::from(max_level)));
    let top_h = grid_dim(level_size(img_h, u32::from(max_level)));
    let mut next_wanted = Vec::with_capacity(
        (top_w as usize) * (top_h as usize)
            + ladder_cells
                .iter()
                .map(|(_, cells)| cells.len())
                .sum::<usize>(),
    );
    for ry in 0..top_h {
        for rx in 0..top_w {
            next_wanted.push(asset.meta().tile_key(max_level, rx, ry));
        }
    }
    for (rung, cells) in ladder_cells {
        for &(x, y) in cells {
            next_wanted.push(asset.meta().tile_key(*rung, x, y));
        }
    }
    asset.stream_mut().replace_wanted(next_wanted);
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal draw-patch builder with explicit carrier sync and basemap hold bounds"
)]
fn build_draw_patches_with_policy(
    asset: &RasterAsset,
    img_w: u32,
    img_h: u32,
    target_level: u8,
    target_cells: &[(u32, u32)],
    min_level: Option<u8>,
    max_carrier_level: Option<u8>,
    gpu_cache: &mut GpuTileCache,
    carrier_keys: &mut HashSet<TileKey>,
) -> Vec<DrawOverlayPatch> {
    let mut patches = Vec::with_capacity(target_cells.len());
    for &(x, y) in target_cells {
        let want_key = asset.meta().tile_key(target_level, x, y);
        // Always touch & protect the finest cached carrier so newly landed fine
        // tiles are never evicted while clamped or withheld.
        let fine_carrier = gpu_cache.find_carrier(&want_key);
        if let Some((fine_key, _)) = &fine_carrier {
            carrier_keys.insert(*fine_key);
        }
        let resolved = match min_level {
            Some(min_lvl) if min_lvl > target_level => ancestor_at_least_level(want_key, min_lvl)
                .and_then(|start_key| gpu_cache.find_carrier(&start_key)),
            _ => fine_carrier,
        };
        let Some((carrier_key, gpu_tile)) = resolved else {
            continue;
        };
        if let Some(max_lvl) = max_carrier_level
            && carrier_key.level > max_lvl
        {
            continue;
        }
        carrier_keys.insert(carrier_key);
        patches.push(make_overlay_patch(
            asset,
            (img_w, img_h),
            target_level,
            (x, y),
            carrier_key,
            gpu_tile,
        ));
    }
    patches
}

#[cfg(test)]
#[path = "frame_tests.rs"]
mod tests;
