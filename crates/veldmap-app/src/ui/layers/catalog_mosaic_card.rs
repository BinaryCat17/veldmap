//! Live catalog-backed temporal mosaic (`CatalogMosaic`) controls inside the
//! Layer List panel: zoom/streaming status, data-driven lens selector,
//! cloud-cover slider, dual-epoch comparison controls (sharing
//! [`super::timeline_compare`] widgets), and Band Math / QA mask styling.

use eframe::egui;
use veldmap_core::domain::{builtin_product_recipes_ref, find_product_recipe, find_sensor_profile};
use veldmap_core::expr::DiffSign;

use crate::layers::{
    CatalogMosaicCompareMode, CatalogMosaicEdit, CatalogMosaicLens, CatalogMosaicSummary, LayerId,
    LayerSummary, LayerSummaryKind, OverlayEdit,
};
use crate::ui::widgets::track_response_drag_commit;
use crate::ui::{ERROR_TEXT_COLOR, WARN_TEXT_COLOR};

use super::LayerUiAction;
use super::band_math_card::show_band_math_controls_with_options;
use super::timeline_compare::{
    DiffRampControls, show_cross_fade_slider, show_diff_colormap_and_stretch,
};

fn mosaic_lenses_for_profile(sensor_profile_id: Option<&str>) -> Vec<CatalogMosaicLens> {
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

/// Format the streaming status line for a `CatalogMosaic` layer (shared across
/// the Raw Layer Stack card and the Timeline Ribbon `▸ Clouds & Scenes` shelf).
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

/// Render the `Max cloud` percentage slider for a `CatalogMosaic` layer with a
/// caller-supplied `egui` drag-commit salt so Raw Layer Stack and Sidebar cards
/// never collide when rendered simultaneously.
pub(in crate::ui) fn show_catalog_mosaic_cloud_slider(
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
/// [`show_catalog_mosaic_compare_style_controls`] so Raw Layer Stack and
/// Sidebar cards never collide when rendered in the same frame.
#[derive(Clone, Copy)]
pub(in crate::ui) struct CatalogCompareSalts {
    pub(in crate::ui) blend: &'static str,
    pub(in crate::ui) cmap: &'static str,
    pub(in crate::ui) stretch: &'static str,
}

/// Render `CrossFade` blend or `ScalarDiff` colormap/stretch controls for a
/// `CatalogMosaic` when temporal comparison is active.
pub(in crate::ui) fn show_catalog_mosaic_compare_style_controls(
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

/// Render live `CatalogMosaic` streaming status, lens, cloud-cover, dual-epoch
/// comparison, and Band Math / QA controls inside a raster layer card.
pub(super) fn show_catalog_mosaic_controls(
    ui: &mut egui::Ui,
    layer: &LayerSummary,
    actions: &mut Vec<LayerUiAction>,
) {
    let LayerSummaryKind::CatalogMosaic(cm) = &layer.kind else {
        return;
    };
    let id = layer.id;

    let status_text = format_catalog_mosaic_status(cm);
    if cm.too_coarse {
        ui.colored_label(WARN_TEXT_COLOR, egui::RichText::new(status_text).small());
    } else {
        ui.weak(egui::RichText::new(status_text).small());
    }

    if cm.last_error.is_some() || cm.failed_scenes > 0 {
        ui.horizontal(|ui| {
            let label = if cm.failed_scenes > 0 {
                format!("{} scene(s) failed", cm.failed_scenes)
            } else {
                "Catalog error".to_owned()
            };
            let err_lbl = ui.colored_label(ERROR_TEXT_COLOR, egui::RichText::new(label).small());
            if let Some(ref err) = cm.last_error {
                err_lbl.on_hover_text(err);
            }
            if ui.small_button("Retry").clicked() {
                actions.push(LayerUiAction::edit_raster(
                    id,
                    OverlayEdit::CatalogMosaic(CatalogMosaicEdit::RetryFailed),
                ));
            }
        });
    }

    ui.horizontal_wrapped(|ui| {
        ui.label(egui::RichText::new("Lens").small());
        for lens in mosaic_lenses_for_profile(cm.sensor_profile_id.as_deref()) {
            let active = cm.lens == lens;
            let label = lens.label();
            if ui
                .selectable_label(active, egui::RichText::new(label).small())
                .clicked()
                && !active
            {
                actions.push(LayerUiAction::edit_raster(
                    id,
                    OverlayEdit::CatalogMosaic(CatalogMosaicEdit::SetLens(lens)),
                ));
            }
        }
    });

    show_catalog_mosaic_cloud_slider(ui, id, "cm_cloud", cm.max_cloud_cover, actions);

    let is_scalar_diff =
        cm.has_clock_comparison && matches!(cm.compare, CatalogMosaicCompareMode::ScalarDiff);
    if cm.has_clock_comparison {
        let is_scalar_lens = cm.lens.is_analytical() && cm.band_math.is_scalar;
        let diff_label = match cm.band_math.diff_sign {
            DiffSign::PostMinusPre => "Diff (B−A)",
            DiffSign::PreMinusPost => "Diff (A−B)",
        };
        ui.horizontal_wrapped(|ui| {
            ui.label(egui::RichText::new("Compare").small());
            let modes: &[(&str, CatalogMosaicCompareMode)] = if is_scalar_lens {
                &[
                    ("Single", CatalogMosaicCompareMode::Single),
                    ("Swipe A↔B", CatalogMosaicCompareMode::EpochSwipe),
                    (diff_label, CatalogMosaicCompareMode::ScalarDiff),
                ]
            } else {
                &[
                    ("Single", CatalogMosaicCompareMode::Single),
                    ("Swipe A↔B", CatalogMosaicCompareMode::EpochSwipe),
                    (
                        "Fade A↔B",
                        CatalogMosaicCompareMode::CrossFade { blend_t: 0.5 },
                    ),
                ]
            };
            for &(label, mode) in modes {
                let active = std::mem::discriminant(&cm.compare) == std::mem::discriminant(&mode);
                if ui
                    .selectable_label(active, egui::RichText::new(label).small())
                    .clicked()
                    && !active
                {
                    actions.push(LayerUiAction::edit_raster(
                        id,
                        OverlayEdit::CatalogMosaic(CatalogMosaicEdit::SetCompareMode(mode)),
                    ));
                }
            }
        });
        show_catalog_mosaic_compare_style_controls(
            ui,
            id,
            cm,
            CatalogCompareSalts {
                blend: "cm_blend_t",
                cmap: "cm_diff_cmap",
                stretch: "cm_diff_stretch",
            },
            actions,
        );
    }

    if cm.lens.is_analytical() || cm.band_math.qa_mask_enabled {
        show_band_math_controls_with_options(
            ui,
            id,
            &cm.band_math,
            !is_scalar_diff,
            true,
            actions,
            |e| OverlayEdit::CatalogMosaic(CatalogMosaicEdit::BandMath(e)),
        );
    }
}
