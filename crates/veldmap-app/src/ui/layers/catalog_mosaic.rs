//! Live catalog-backed temporal mosaic (`CatalogMosaic`) helpers:
//! sensor-driven lens list, calm user-facing status + detailed telemetry tooltip,
//! cloud-cover slider, and dual-epoch comparison style controls.

use eframe::egui;
use veldmap_core::domain::{builtin_product_recipes_ref, find_product_recipe, find_sensor_profile};

use crate::layers::{
    CatalogMosaicCompareMode, CatalogMosaicEdit, CatalogMosaicLens, CatalogMosaicSummary, LayerId,
    OverlayEdit,
};
use crate::ui::widgets::track_response_drag_commit;

use super::LayerUiAction;
use super::timeline_compare::{
    DiffRampControls, show_cross_fade_slider, show_diff_colormap_and_stretch,
};

/// Return the ordered list of valid inline visualization indices / lenses for a
/// `CatalogMosaic` layer (never includes cross-layer recipes or `"Custom Band Math…"`).
pub(super) fn mosaic_lenses_for_profile(sensor_profile_id: Option<&str>) -> Vec<CatalogMosaicLens> {
    let profile = sensor_profile_id
        .and_then(find_sensor_profile)
        .or_else(|| find_sensor_profile("sentinel-2-l2a"));
    let mut lenses = Vec::new();
    let supports_true_color = profile.as_ref().is_none_or(|p| {
        !p.visual_asset_aliases.is_empty()
            || find_product_recipe("true_color").is_some_and(|r| p.supports_recipe(&r))
    });
    if supports_true_color {
        lenses.push(CatalogMosaicLens::TrueColor);
    }
    for recipe in builtin_product_recipes_ref() {
        if recipe.id == "true_color" || recipe.is_cross_layer() {
            continue;
        }
        if profile.as_ref().is_none_or(|p| p.supports_recipe(recipe)) {
            lenses.push(CatalogMosaicLens::analytical(recipe.id.clone()));
        }
    }
    lenses
}

/// Calm user-facing status text + detailed pool telemetry tooltip for a
/// `CatalogMosaic` layer card. `tiles_in_flight` reflects active tile fetches
/// on the visible mosaic so the status line and loading shimmer never disagree.
pub(super) fn catalog_mosaic_calm_status(
    cm: &CatalogMosaicSummary,
    tiles_in_flight: bool,
) -> (String, String, bool) {
    let telemetry = format_catalog_mosaic_status(cm);
    if cm.too_coarse {
        ("Zoom in to stream 10 m".to_owned(), telemetry, true)
    } else if cm.discovering_pages > 0
        || cm.hydrating_items > 0
        || cm.loading_scenes > 0
        || tiles_in_flight
    {
        ("Streaming 10 m Sentinel-2…".to_owned(), telemetry, false)
    } else if cm.visible_open_scenes > 0 {
        ("Ready · 10 m Sentinel-2".to_owned(), telemetry, false)
    } else {
        ("Waiting for scene coverage".to_owned(), telemetry, false)
    }
}

/// Format detailed streaming telemetry for hover tooltips and the Timeline
/// `▸ Clouds & Scenes` shelf.
pub(in crate::ui) fn format_catalog_mosaic_status(cm: &CatalogMosaicSummary) -> String {
    if cm.too_coarse {
        format!(
            "Zoom in to ≤{:.0} m/px (≤{} MGRS tiles) to stream 10 m {}",
            cm.required_mpp,
            cm.max_tiles,
            cm.lens.label()
        )
    } else {
        let mut parts = vec![format!(
            "{} open · {} MGRS",
            cm.visible_open_scenes, cm.visible_mgrs_count
        )];
        if let Some(stream) = &cm.active_stream_kind {
            parts.push(format!("{stream:?}"));
        }
        if cm.discovering_pages > 0 {
            parts.push(format!("{} catalog", cm.discovering_pages));
        }
        if cm.hydrating_items > 0 {
            parts.push(format!("{} hydrating", cm.hydrating_items));
        }
        if cm.loading_scenes > 0 {
            parts.push(format!("{} loading", cm.loading_scenes));
        }
        parts.join(" · ")
    }
}

/// Render the `Max cloud` percentage slider for a `CatalogMosaic` layer.
pub(super) fn show_catalog_mosaic_cloud_slider(
    ui: &mut egui::Ui,
    id: LayerId,
    drag_salt: &'static str,
    max_cloud_cover: f32,
    actions: &mut Vec<LayerUiAction>,
) {
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Max cloud").small());
        let mut max_cc = max_cloud_cover;
        let r = ui.add(
            egui::Slider::new(&mut max_cc, 0.0..=100.0)
                .step_by(5.0)
                .suffix("%")
                .fixed_decimals(0),
        );
        if let Some(commit) = track_response_drag_commit(ui, (drag_salt, id), &r).into_commit() {
            actions.push(LayerUiAction::edit_raster_drag(
                id,
                OverlayEdit::CatalogMosaic(CatalogMosaicEdit::SetMaxCloudCover(max_cc)),
                commit,
            ));
        }
    });
}

/// Distinct `egui` widget ID salts passed into
/// [`show_catalog_mosaic_compare_style_controls`].
#[derive(Clone, Copy)]
pub(super) struct CatalogCompareSalts {
    pub(super) blend: &'static str,
    pub(super) cmap: &'static str,
    pub(super) stretch: &'static str,
}

/// Render `CrossFade` blend or `ScalarDiff` colormap/stretch controls for a
/// `CatalogMosaic` when temporal comparison is active.
pub(super) fn show_catalog_mosaic_compare_style_controls(
    ui: &mut egui::Ui,
    id: LayerId,
    cm: &CatalogMosaicSummary,
    salts: CatalogCompareSalts,
    actions: &mut Vec<LayerUiAction>,
) {
    if !cm.has_clock_comparison {
        return;
    }
    if let CatalogMosaicCompareMode::CrossFade { blend_t } = cm.compare {
        show_cross_fade_slider(ui, id, salts.blend, blend_t, actions, |t| {
            OverlayEdit::CatalogMosaic(CatalogMosaicEdit::SetBlendT(t))
        });
    } else if matches!(cm.compare, CatalogMosaicCompareMode::ScalarDiff) {
        show_diff_colormap_and_stretch(
            ui,
            id,
            DiffRampControls {
                cmap_salt: salts.cmap,
                stretch_salt: salts.stretch,
                colormap: cm.diff_colormap,
                invert_colormap: cm.diff_invert_colormap,
                stretch_min: cm.diff_stretch_min,
                stretch_max: cm.diff_stretch_max,
            },
            actions,
            |colormap, invert| {
                OverlayEdit::CatalogMosaic(CatalogMosaicEdit::SetDiffColormap { colormap, invert })
            },
            |min, max| {
                OverlayEdit::CatalogMosaic(CatalogMosaicEdit::SetDiffStretchRange { min, max })
            },
        );
    }
}
