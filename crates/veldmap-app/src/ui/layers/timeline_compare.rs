//! Dual-epoch comparison style controls shared across multi-temporal `Timeline`
//! and `CatalogMosaic` cards: cross-fade `blend_t` slider and scalar diff
//! colormap + stretch controls.
//!
//! Mode switching (`Swipe` / `Fade` / `Δ Diff`) and Epoch A/B date picking live
//! in ONE unified place: the Top-Center Compare Bar and bottom Timeline pill.

use eframe::egui;

use crate::colormap::ColormapId;
use crate::layers::{LayerId, OverlayEdit};
use crate::ui::widgets::{paint_colormap_ramp, track_response_drag_commit};

use super::LayerUiAction;
use super::style_controls::{MinMaxEvent, show_colormap_picker, show_min_max_drag};

/// Visual state and egui ID salts for shared scalar-diff colormap + stretch
/// controls across `Timeline` and `CatalogMosaic` layer cards.
#[derive(Clone, Copy, Debug)]
pub(in crate::ui) struct DiffRampControls {
    pub(in crate::ui) cmap_salt: &'static str,
    pub(in crate::ui) stretch_salt: &'static str,
    pub(in crate::ui) colormap: ColormapId,
    pub(in crate::ui) invert_colormap: bool,
    pub(in crate::ui) stretch_min: f64,
    pub(in crate::ui) stretch_max: f64,
}

/// Shared scalar-diff colormap picker, ramp preview, and `Min`/`Max` drag-commit
/// stretch controls reused across `Timeline` and `CatalogMosaic` cards.
pub(in crate::ui) fn show_diff_colormap_and_stretch(
    ui: &mut egui::Ui,
    id: LayerId,
    spec: DiffRampControls,
    actions: &mut Vec<LayerUiAction>,
    mut make_colormap_edit: impl FnMut(ColormapId, bool) -> OverlayEdit,
    mut make_stretch_edit: impl FnMut(f64, f64) -> OverlayEdit,
) {
    show_colormap_picker(
        ui,
        (spec.cmap_salt, id),
        spec.colormap,
        spec.invert_colormap,
        |colormap, invert| {
            actions.push(LayerUiAction::edit_raster(
                id,
                make_colormap_edit(colormap, invert),
            ));
        },
    );

    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width().max(80.0), 8.0),
        egui::Sense::hover(),
    );
    paint_colormap_ramp(ui.painter(), rect, spec.colormap, spec.invert_colormap, 32);

    if let MinMaxEvent::Drag { min, max, commit } = show_min_max_drag(
        ui,
        (spec.stretch_salt, id),
        spec.stretch_min,
        spec.stretch_max,
        None,
    ) && (max - min).abs() > 1e-9
    {
        actions.push(LayerUiAction::edit_raster_drag(
            id,
            make_stretch_edit(min, max),
            commit,
        ));
    }
}

/// Shared cross-fade `blend_t` slider with drag-commit tracking reused across
/// `Timeline` and `CatalogMosaic` cards.
pub(in crate::ui) fn show_cross_fade_slider(
    ui: &mut egui::Ui,
    id: LayerId,
    drag_salt: &str,
    mut blend_t: f32,
    actions: &mut Vec<LayerUiAction>,
    make_edit: impl FnOnce(f32) -> OverlayEdit,
) {
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("A ↔ B").small());
        let r = ui.add(
            egui::Slider::new(&mut blend_t, 0.0..=1.0)
                .fixed_decimals(2)
                .trailing_fill(true),
        );
        if let Some(commit) = track_response_drag_commit(ui, (drag_salt, id), &r).into_commit() {
            actions.push(LayerUiAction::edit_raster_drag(
                id,
                make_edit(blend_t),
                commit,
            ));
        }
    });
}
