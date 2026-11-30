//! Per-frame LOD selection, single-logical-pyramid tile budgeting, and
//! [`DrawDemMosaicLayer`] assembly for `LayerKind::DemMosaic`.

use crate::render::{
    DrawDemMosaicGeocell, DrawDemMosaicLayer, DrawOverlayContent, DrawOverlayLayer,
    OverlayVertexLayout, ReliefTrackParams,
};

use super::super::dem_mosaic::{DemMosaicLayerData, GeocellCoord, visible_geocells_for_camera};
use super::{
    LayerFrameCtx, PrepareFrameCtx, PreparedAssetPlan, finish_single_asset,
    prepare_single_asset_with_cap,
};

pub(super) fn prepare_dem_mosaic_layer(
    dm: &mut DemMosaicLayerData,
    ctx: &PrepareFrameCtx<'_>,
) -> Vec<(GeocellCoord, PreparedAssetPlan)> {
    let query = visible_geocells_for_camera(
        ctx.camera,
        ctx.frustum,
        ctx.viewport_mpp,
        ctx.width_px,
        ctx.height_px,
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

    // Divide strictly 1 logical pyramid's tile budget across all visible open
    // geocells so N geocells never starve the basemap or sibling overlays.
    let mosaic_weight = dm.logical_appetite_weight_bytes();
    let appetite_bytes = ctx
        .gpu_cache
        .proportional_pyramid_byte_cap(mosaic_weight, ctx.total_appetite_weight);
    let mosaic_cap_tiles = (appetite_bytes / dm.observed_tile_bytes()).max(1);
    let per_geocell_cap = (mosaic_cap_tiles / visible_open_count.max(1)).max(1);

    let mut plans = Vec::with_capacity(visible_open_count);
    for coord in visible_coords {
        if let Some(asset) = dm.open_asset_mut(coord) {
            let plan = prepare_single_asset_with_cap(asset, ctx, Some(per_geocell_cap));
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
        geocells.push(DrawDemMosaicGeocell {
            warp,
            scale: (scale * z_to_m) as f32,
            offset: (offset * z_to_m) as f32,
        });
    }

    if geocells.is_empty() {
        return None;
    }

    let r = dm.style();
    Some(DrawOverlayLayer {
        layer_id,
        opacity,
        content: DrawOverlayContent::DemMosaic(Box::new(DrawDemMosaicLayer {
            relief: ReliefTrackParams {
                scale: 1.0,
                offset: 0.0,
                mode: r.mode(),
                blend_mode: r.blend_mode(),
                sun_azimuth_deg: r.sun_azimuth_deg(),
                sun_altitude_deg: r.sun_altitude_deg(),
                z_factor: r.z_factor(),
                slope_max_deg: r.slope_max_deg(),
                colormap: r.colormap(),
                invert_colormap: r.invert_colormap(),
            },
            geocells,
        })),
    })
}
