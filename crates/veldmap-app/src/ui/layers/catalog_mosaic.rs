//! Live catalog-backed temporal mosaic (`CatalogMosaic`) helpers:
//! sensor-driven lens list, calm user-facing status + detailed telemetry tooltip,
//! and dual-epoch comparison style controls.

use eframe::egui;
use veldmap_core::domain::{builtin_product_recipes_ref, find_product_recipe, find_sensor_profile};

use crate::layers::{
    CatalogMosaicCompareMode, CatalogMosaicEdit, CatalogMosaicLens, CatalogMosaicSummary,
    CatalogStreamKind, LayerId, OverlayEdit,
};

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

/// Return a plain-English, contradiction-free message stating the actual
/// reason a `CatalogMosaic` layer is currently `too_coarse`.
pub(in crate::ui) fn catalog_too_coarse_reason(
    viewport_mpp: f64,
    required_mpp: f64,
    visible_mgrs_count: usize,
    max_tiles: usize,
) -> &'static str {
    if viewport_mpp.is_finite()
        && viewport_mpp > 0.0
        && viewport_mpp <= required_mpp
        && visible_mgrs_count > max_tiles
    {
        "Zoom in closer to load 10 m Sentinel-2 (too many tiles in view)"
    } else {
        "Zoom in closer to stream 10 m Sentinel-2"
    }
}

/// Return a detailed tooltip explaining the active zoom/tile-count streaming
/// threshold without contradicting the current viewport GSD.
pub(in crate::ui) fn catalog_too_coarse_tooltip(
    viewport_mpp: f64,
    required_mpp: f64,
    visible_mgrs_count: usize,
    max_tiles: usize,
) -> String {
    if viewport_mpp.is_finite()
        && viewport_mpp > 0.0
        && viewport_mpp <= required_mpp
        && visible_mgrs_count > max_tiles
    {
        format!(
            "Currently viewing {visible_mgrs_count} MGRS tiles at {viewport_mpp:.0} m/px (limit: ≤{max_tiles} tiles)."
        )
    } else if viewport_mpp.is_finite() && viewport_mpp > 0.0 {
        format!(
            "Live Sentinel-2 L2A streams at ≤{required_mpp:.0} m/px and ≤{max_tiles} visible MGRS tiles (currently {viewport_mpp:.0} m/px)."
        )
    } else {
        format!(
            "Live Sentinel-2 L2A streams at ≤{required_mpp:.0} m/px and ≤{max_tiles} visible MGRS tiles."
        )
    }
}

/// Human-readable label for a [`CatalogStreamKind`] (never leaks raw Rust
/// `Debug` formatting like `BandMath("true_color")`).
pub(in crate::ui) fn catalog_stream_kind_label(
    stream: &CatalogStreamKind,
    lens: &CatalogMosaicLens,
) -> String {
    match stream {
        CatalogStreamKind::Visual => "True Color".to_owned(),
        CatalogStreamKind::BandMath(recipe_id) => find_product_recipe(recipe_id)
            .map(|r| r.short_label)
            .unwrap_or_else(|| lens.label()),
    }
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
        let short = if cm.viewport_mpp.is_finite()
            && cm.viewport_mpp > 0.0
            && cm.viewport_mpp <= cm.required_mpp
            && cm.visible_mgrs_count > cm.max_tiles
        {
            "Zoom in closer (too many tiles)".to_owned()
        } else {
            "Zoom in closer to stream 10 m".to_owned()
        };
        (short, telemetry, true)
    } else if cm.is_primary_loading() || tiles_in_flight {
        ("Streaming 10 m Sentinel-2…".to_owned(), telemetry, false)
    } else if cm.no_clear_imagery {
        let msg = if cm.temporal_mode.is_single_pass()
            && cm.visible_open_scenes == 0
            && cm.winning_center_date.is_none()
        {
            "No pass on this date"
        } else {
            "No clear imagery on this date"
        };
        (msg.to_owned(), telemetry, true)
    } else if cm.visible_open_scenes > 0 {
        ("Ready · 10 m Sentinel-2".to_owned(), telemetry, false)
    } else if cm.last_error.is_some() || cm.failed_scenes > 0 {
        ("Scene load failed".to_owned(), telemetry, true)
    } else if cm.is_offline {
        ("Offline · no cached scene".to_owned(), telemetry, true)
    } else if cm.auto_stream_paused {
        ("Streaming paused (Metered)".to_owned(), telemetry, true)
    } else {
        ("Waiting for scene coverage".to_owned(), telemetry, false)
    }
}

/// Format detailed streaming telemetry for hover tooltips and the Timeline
/// `▸ Clouds & Scenes` shelf.
pub(in crate::ui) fn format_catalog_mosaic_status(cm: &CatalogMosaicSummary) -> String {
    if cm.too_coarse {
        catalog_too_coarse_tooltip(
            cm.viewport_mpp,
            cm.required_mpp,
            cm.visible_mgrs_count,
            cm.max_tiles,
        )
    } else {
        let mut parts = vec![format!(
            "{} open · {} MGRS",
            cm.visible_open_scenes, cm.visible_mgrs_count
        )];
        if let Some(stream) = &cm.active_stream_kind {
            parts.push(catalog_stream_kind_label(stream, &cm.lens));
        }
        if cm.discovering_pages > 0 {
            parts.push(format!("{} catalog", cm.discovering_pages));
        }
        if cm.background_discovering_pages > 0 {
            parts.push(format!("{} timeline bg", cm.background_discovering_pages));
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
