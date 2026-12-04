//! Per-frame UI-thread overlay LOD selection, frustum culling, wanted-set
//! reconciliation, and immutable [`DrawOverlayLayer`] patch assembly across
//! `SingleRaster`, multi-asset `BandMath`, and multi-temporal `Timeline`
//! layers.

mod catalog_mosaic;
mod dem_mosaic;
mod timeline;

use std::collections::HashSet;
use std::sync::Arc;

use veldmap_core::geo::{Camera, CullFrustum};
use veldmap_core::tile::{
    CarrierLayout, PixelFormat, TileKey, cell_image_rect, cell_uv_rect, grid_dim, level_segments,
    level_size,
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

pub(super) fn prepare_single_asset_with_cap(
    asset: &mut RasterAsset,
    ctx: &PrepareFrameCtx<'_>,
    cap_override: Option<usize>,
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
        .sharpest_level(img_w, img_h, ctx.viewport_mpp, max_level);
    let (target_level, target_cells) = select_target_rung(asset, sharpest, cap_tiles, ctx.frustum);

    let ladder = asset.meta().ladder(target_level);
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

/// Divide a mosaic's logical-pyramid VRAM tile budget across `slot_count`
/// visible open slots so multi-scene mosaics never starve the basemap.
pub(super) fn per_slot_tile_cap(
    mosaic_weight: u64,
    observed_tile_bytes: usize,
    slot_count: usize,
    ctx: &PrepareFrameCtx<'_>,
) -> usize {
    let appetite_bytes = ctx
        .gpu_cache
        .proportional_pyramid_byte_cap(mosaic_weight, ctx.total_appetite_weight);
    let mosaic_cap_tiles = (appetite_bytes / observed_tile_bytes.max(1)).max(1);
    (mosaic_cap_tiles / slot_count.max(1)).max(1)
}

pub(super) fn finish_single_asset<'layers>(
    asset: &'layers RasterAsset,
    plan: PreparedAssetPlan,
    ctx: &mut LayerFrameCtx<'_, 'layers>,
) -> WarpPatchSet {
    let segments = level_segments(
        asset.geo().frame(),
        plan.img_w,
        plan.img_h,
        plan.target_level,
    );
    let patches = build_draw_patches(
        asset,
        plan.img_w,
        plan.img_h,
        plan.target_level,
        &plan.target_cells,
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

fn finish_scaled_piece<'layers>(
    asset: &'layers RasterAsset,
    plan: PreparedAssetPlan,
    extra_scale: f64,
    ctx: &mut LayerFrameCtx<'_, 'layers>,
) -> Option<DrawScaledPatchSet> {
    let warp = finish_single_asset(asset, plan, ctx);
    if warp.is_empty() {
        return None;
    }
    let (scale, offset) = asset.band_scale_offset();
    Some(DrawScaledPatchSet {
        warp,
        scale: (scale * extra_scale) as f32,
        offset: (offset * extra_scale) as f32,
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
    let band_count = match source {
        BandEpochSource::Assets(a) => a.len(),
        BandEpochSource::Operands(b) => b.len(),
    };
    let mut draw_bands = Vec::with_capacity(band_count);
    let mut all_have_patches = band_count > 0 && band_plans.len() == band_count;
    for (idx, plan) in band_plans.into_iter().enumerate() {
        let mut pieces = Vec::with_capacity(plan.pieces.len());
        for (coord_opt, asset_plan) in plan.pieces {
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
            if let Some((asset, extra_scale)) = resolved
                && let Some(piece) = finish_scaled_piece(asset, asset_plan, extra_scale, ctx)
            {
                pieces.push(piece);
            }
        }
        if pieces.is_empty() {
            all_have_patches = false;
        }
        draw_bands.push(DrawScratchBand::from_pieces(pieces));
    }
    let draw_qa = if let (Some(qa_asset), Some(qa_plan)) = (qa, qa_plan) {
        let nodata_value = qa_gpu_nodata_value(qa_asset, style.qa_schema(), style.qa_mask_bits());
        let warp = finish_single_asset(qa_asset, qa_plan, ctx);
        (!warp.is_empty()).then(|| DrawScratchMask { warp, nodata_value })
    } else {
        None
    };
    // QA mask readiness gate: never render an unmasked cloudy scene over a
    // clean fallback scene while its attached QA mask (`SCL.tif` / `QA_PIXEL`)
    // has not yet uploaded at least one coarse carrier tile.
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

fn build_draw_patches(
    asset: &RasterAsset,
    img_w: u32,
    img_h: u32,
    target_level: u8,
    target_cells: &[(u32, u32)],
    gpu_cache: &mut GpuTileCache,
    carrier_keys: &mut HashSet<TileKey>,
) -> Vec<DrawOverlayPatch> {
    let mut patches = Vec::with_capacity(target_cells.len());
    for &(x, y) in target_cells {
        let want_key = asset.meta().tile_key(target_level, x, y);
        let Some((carrier_key, gpu_tile)) = gpu_cache.find_carrier(&want_key) else {
            continue;
        };
        carrier_keys.insert(carrier_key);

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
        patches.push(DrawOverlayPatch {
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
        });
    }
    patches
}
