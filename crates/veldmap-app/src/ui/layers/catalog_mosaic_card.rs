//! Live catalog-backed temporal mosaic (`CatalogMosaic`) controls inside the
//! Layer List panel: zoom/streaming status, lens selector, cloud-cover slider,
//! dual-epoch comparison controls (sharing [`super::timeline_compare`] widgets),
//! and Band Math / `SCL` cloud-mask styling.

use eframe::egui;

use crate::layers::{
    BandMathPreset, CatalogMosaicCompareMode, CatalogMosaicEdit, CatalogMosaicLens, LayerSummary,
    LayerSummaryKind, OverlayEdit,
};
use crate::ui::widgets::track_response_drag_commit;
use crate::ui::{ERROR_TEXT_COLOR, WARN_TEXT_COLOR};

use super::LayerUiAction;
use super::band_math_card::show_band_math_controls_with_options;
use super::timeline_compare::{
    DiffRampControls, show_cross_fade_slider, show_diff_colormap_and_stretch,
};

const CATALOG_MOSAIC_LENSES: [CatalogMosaicLens; 6] = [
    CatalogMosaicLens::TrueColor,
    CatalogMosaicLens::Analytical(BandMathPreset::Ndvi),
    CatalogMosaicLens::Analytical(BandMathPreset::Ndwi),
    CatalogMosaicLens::Analytical(BandMathPreset::Nbr),
    CatalogMosaicLens::Analytical(BandMathPreset::Ndsi),
    CatalogMosaicLens::Analytical(BandMathPreset::FalseColorNir),
];

/// Render live `CatalogMosaic` streaming status, lens, cloud-cover, dual-epoch
/// comparison, and Band Math / `SCL` controls inside a raster layer card.
pub(super) fn show_catalog_mosaic_controls(
    ui: &mut egui::Ui,
    layer: &LayerSummary,
    actions: &mut Vec<LayerUiAction>,
) {
    let LayerSummaryKind::CatalogMosaic(cm) = &layer.kind else {
        return;
    };
    let id = layer.id;

    if cm.too_coarse {
        ui.colored_label(
            WARN_TEXT_COLOR,
            egui::RichText::new(format!(
                "Zoom in to ≤{:.0} m/px (≤{} MGRS tiles) to stream 10 m {}",
                cm.required_mpp,
                cm.max_tiles,
                cm.lens.label()
            ))
            .small(),
        );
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
        ui.weak(egui::RichText::new(parts.join(" · ")).small());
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
        for lens in CATALOG_MOSAIC_LENSES {
            let active = cm.lens == lens;
            if ui
                .selectable_label(active, egui::RichText::new(lens.label()).small())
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

    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Max cloud").small());
        let mut max_cc = cm.max_cloud_cover;
        let r = ui.add(
            egui::Slider::new(&mut max_cc, 0.0..=100.0)
                .step_by(5.0)
                .suffix("%")
                .fixed_decimals(0),
        );
        if let Some(commit) = track_response_drag_commit(ui, ("cm_cloud", id), &r).into_commit() {
            actions.push(LayerUiAction::edit_raster_drag(
                id,
                OverlayEdit::CatalogMosaic(CatalogMosaicEdit::SetMaxCloudCover(max_cc)),
                commit,
            ));
        }
    });

    let is_scalar_diff =
        cm.has_clock_comparison && matches!(cm.compare, CatalogMosaicCompareMode::ScalarDiff);
    if cm.has_clock_comparison {
        let is_scalar_lens = cm.lens.is_analytical() && cm.band_math.formula.is_scalar();
        ui.horizontal_wrapped(|ui| {
            ui.label(egui::RichText::new("Compare").small());
            let modes: &[(&str, CatalogMosaicCompareMode)] = if is_scalar_lens {
                &[
                    ("Single", CatalogMosaicCompareMode::Single),
                    ("Swipe A↔B", CatalogMosaicCompareMode::EpochSwipe),
                    ("Diff (B−A)", CatalogMosaicCompareMode::ScalarDiff),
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
        if let CatalogMosaicCompareMode::CrossFade { blend_t } = cm.compare {
            show_cross_fade_slider(ui, id, "cm_blend_t", blend_t, actions, |t| {
                OverlayEdit::CatalogMosaic(CatalogMosaicEdit::SetBlendT(t))
            });
        } else if is_scalar_diff {
            show_diff_colormap_and_stretch(
                ui,
                id,
                DiffRampControls {
                    cmap_salt: "cm_diff_cmap",
                    stretch_salt: "cm_diff_stretch",
                    colormap: cm.diff_colormap,
                    invert_colormap: cm.diff_invert_colormap,
                    stretch_min: cm.diff_stretch_min,
                    stretch_max: cm.diff_stretch_max,
                },
                actions,
                |colormap, invert| {
                    OverlayEdit::CatalogMosaic(CatalogMosaicEdit::SetDiffColormap {
                        colormap,
                        invert,
                    })
                },
                |min, max| {
                    OverlayEdit::CatalogMosaic(CatalogMosaicEdit::SetDiffStretchRange { min, max })
                },
            );
        }
    }

    if cm.lens.is_analytical() || cm.band_math.scl_mask_enabled {
        show_band_math_controls_with_options(
            ui,
            id,
            &cm.band_math,
            !is_scalar_diff,
            actions,
            |e| OverlayEdit::CatalogMosaic(CatalogMosaicEdit::BandMath(e)),
        );
    }
}
