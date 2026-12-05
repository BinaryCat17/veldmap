//! Per-frame LOD selection, single-logical-pyramid tile budgeting, and
//! [`DrawDemMosaicLayer`] assembly for `LayerKind::DemMosaic`.

use crate::render::{
    DrawDemMosaicLayer, DrawOverlayContent, DrawOverlayLayer, DrawScaledPatchSet,
    OverlayVertexLayout,
};

use super::super::dem_mosaic::{
    DemMosaicLayerData, DemMosaicLodTier, GeocellCoord, REGIONAL_OVERVIEW_MIN_LEVEL,
    visible_geocells_for_camera_with_hysteresis,
};
use super::{
    LayerFrameCtx, PrepareFrameCtx, PreparedAssetPlan, finish_single_asset, per_slot_tile_cap,
    prepare_single_asset_with_cap_and_min_level,
};

pub(super) fn prepare_dem_mosaic_layer(
    dm: &mut DemMosaicLayerData,
    ctx: &PrepareFrameCtx<'_>,
) -> Vec<(GeocellCoord, PreparedAssetPlan)> {
    let query = visible_geocells_for_camera_with_hysteresis(
        ctx.camera,
        ctx.frustum,
        ctx.viewport_mpp,
        ctx.width_px,
        ctx.height_px,
        dm.lod_tier(),
    );
    dm.update_visible_geocells(query);
    if dm.too_coarse() {
        return Vec::new();
    }

    let visible_coords: Vec<GeocellCoord> = dm.visible_geocells().to_vec();
    let visible_open_count = dm.visible_open_count();
    if visible_open_count == 0 {
        return Vec::new();
    }

    // Spatially adjacent geocells partition the screen (overlap depth = 1),
    // so divide strictly by 1 logical pyramid's tile weight without starving
    // multi-geocell views.
    let per_geocell_cap = per_slot_tile_cap(
        dm.logical_appetite_weight_bytes(),
        dm.observed_tile_bytes(),
        1,
        ctx,
    );

    let min_level = match dm.lod_tier() {
        DemMosaicLodTier::RegionalOverview => REGIONAL_OVERVIEW_MIN_LEVEL,
        DemMosaicLodTier::Detailed | DemMosaicLodTier::TooCoarse => 0,
    };

    let mut plans = Vec::with_capacity(visible_open_count);
    for coord in visible_coords {
        if let Some(asset) = dm.open_asset_mut(coord) {
            let plan = prepare_single_asset_with_cap_and_min_level(
                asset,
                ctx,
                Some(per_geocell_cap),
                min_level,
            );
            plans.push((coord, plan));
        }
    }
    plans
}

pub(super) fn finish_dem_mosaic_layer<'layers>(
    layer_id: u64,
    opacity: f32,
    dm: &'layers DemMosaicLayerData,
    plans: Vec<(GeocellCoord, PreparedAssetPlan)>,
    ctx: &mut LayerFrameCtx<'_, 'layers>,
) -> Option<DrawOverlayLayer> {
    if dm.too_coarse() || plans.is_empty() {
        return None;
    }

    let mut geocells = Vec::with_capacity(plans.len());
    for (coord, plan) in plans {
        let Some(asset) = dm.open_asset(coord) else {
            continue;
        };
        let mut warp = finish_single_asset(asset, plan, ctx);
        if warp.is_empty() {
            continue;
        }
        for patch in &mut warp.patches {
            patch.mesh_key.layout = OverlayVertexLayout::Relief;
        }
        let (scale, offset) = asset.band_scale_offset();
        let z_to_m = asset.vertical_to_metres();
        geocells.push(DrawScaledPatchSet {
            warp,
            scale: (scale * z_to_m) as f32,
            offset: (offset * z_to_m) as f32,
            nodata_u16: None,
        });
    }

    if geocells.is_empty() {
        return None;
    }

    Some(DrawOverlayLayer {
        layer_id,
        opacity,
        content: DrawOverlayContent::DemMosaic(Box::new(DrawDemMosaicLayer {
            relief: dm.style().to_track_params(1.0, 0.0),
            geocells,
        })),
    })
}
