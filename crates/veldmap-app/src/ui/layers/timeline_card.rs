//! Multi-temporal `Timeline` overlay controls inside the Layer List panel:
//! date scrubber, prev/next stepping, cloud-cover filter, dual-epoch comparison
//! controls ([`super::timeline_compare`]), and shared Band Math / Single-raster
//! scientific & categorical / `QA` controls.

use eframe::egui;

use crate::layers::{
    LayerId, OverlayEdit, TimelineCompareMode, TimelineEdit, TimelineEpochLoadState,
    TimelineSummary,
};
use crate::ui::ERROR_TEXT_COLOR;
use crate::ui::widgets::track_response_drag_commit;

use super::LayerUiAction;
use super::band_math_card::show_band_math_controls_with_options;
use super::style_controls::{
    show_categorical_controls_with, show_nodata_override_controls, show_scientific_controls_with,
};
use super::timeline_compare::{
    DiffRampControls, show_cross_fade_slider, show_diff_colormap_and_stretch,
};

pub(super) fn show_epoch_load_badge(
    ui: &mut egui::Ui,
    id: LayerId,
    epoch_idx: usize,
    load_state: TimelineEpochLoadState,
    error_tooltip: &str,
    actions: &mut Vec<LayerUiAction>,
) {
    match load_state {
        TimelineEpochLoadState::Loading => {
            ui.spinner();
        }
        TimelineEpochLoadState::Failed => {
            ui.colored_label(ERROR_TEXT_COLOR, egui::RichText::new("failed").small())
                .on_hover_text(error_tooltip);
            if ui.small_button("Retry").clicked() {
                actions.push(LayerUiAction::edit_raster(
                    id,
                    OverlayEdit::Timeline(TimelineEdit::RetryEpoch(epoch_idx)),
                ));
            }
        }
        TimelineEpochLoadState::Unloaded | TimelineEpochLoadState::Ready => {}
    }
}

fn show_active_epoch_header(
    ui: &mut egui::Ui,
    id: LayerId,
    tl: &TimelineSummary,
    filtered_pos: usize,
    filtered_len: usize,
    actions: &mut Vec<LayerUiAction>,
) {
    ui.horizontal(|ui| {
        if let Some(ep) = tl.epochs.get(tl.active_idx) {
            ui.strong(egui::RichText::new(&ep.date_label).small())
                .on_hover_text(&ep.label);
            if let Some(cc) = ep.cloud_cover {
                ui.weak(egui::RichText::new(format!("· {cc:.0}% cloud")).small());
            }
            show_epoch_load_badge(
                ui,
                id,
                tl.active_idx,
                ep.load_state,
                ep.error.as_deref().unwrap_or("epoch failed to open"),
                actions,
            );
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.weak(egui::RichText::new(format!("{}/{filtered_len}", filtered_pos + 1)).small());
        });
    });
}

fn show_scrubber_bar(
    ui: &mut egui::Ui,
    id: LayerId,
    tl: &TimelineSummary,
    filtered_pos: usize,
    filtered_len: usize,
    actions: &mut Vec<LayerUiAction>,
) {
    ui.horizontal(|ui| {
        if ui
            .add_enabled(filtered_pos > 0, egui::Button::new("◀").small())
            .on_hover_text("Previous date")
            .clicked()
        {
            actions.push(LayerUiAction::edit_raster(
                id,
                OverlayEdit::Timeline(TimelineEdit::StepEpoch(-1)),
            ));
        }
        let mut pos = filtered_pos;
        let slider = ui.add(
            egui::Slider::new(&mut pos, 0..=filtered_len - 1)
                .show_value(false)
                .trailing_fill(true),
        );
        if let Some(commit) =
            track_response_drag_commit(ui, ("tl_scrub", id), &slider).into_commit()
        {
            let target_idx = tl
                .filtered_indices
                .get(pos)
                .copied()
                .unwrap_or(tl.active_idx);
            actions.push(LayerUiAction::edit_raster_drag(
                id,
                OverlayEdit::Timeline(TimelineEdit::SetActiveEpoch(target_idx)),
                commit,
            ));
        }
        if ui
            .add_enabled(
                filtered_pos + 1 < filtered_len,
                egui::Button::new("▶").small(),
            )
            .on_hover_text("Next date")
            .clicked()
        {
            actions.push(LayerUiAction::edit_raster(
                id,
                OverlayEdit::Timeline(TimelineEdit::StepEpoch(1)),
            ));
        }
    });
}

fn show_cloud_filter_row(
    ui: &mut egui::Ui,
    id: LayerId,
    tl: &TimelineSummary,
    actions: &mut Vec<LayerUiAction>,
) {
    ui.horizontal(|ui| {
        let mut enabled = tl.max_cloud_cover.is_some();
        if ui
            .checkbox(&mut enabled, egui::RichText::new("Max cloud").small())
            .changed()
        {
            actions.push(LayerUiAction::edit_raster(
                id,
                OverlayEdit::Timeline(TimelineEdit::SetCloudFilter(enabled.then_some(25.0))),
            ));
        }
        if let Some(mut limit) = tl.max_cloud_cover {
            let r = ui.add(
                egui::Slider::new(&mut limit, 0.0..=100.0)
                    .suffix("%")
                    .fixed_decimals(0),
            );
            if let Some(commit) = track_response_drag_commit(ui, ("tl_cloud", id), &r).into_commit()
            {
                actions.push(LayerUiAction::edit_raster_drag(
                    id,
                    OverlayEdit::Timeline(TimelineEdit::SetCloudFilter(Some(limit))),
                    commit,
                ));
            }
        }
    });
}

pub(in crate::ui) fn show_timeline_controls(
    ui: &mut egui::Ui,
    id: LayerId,
    tl: &TimelineSummary,
    actions: &mut Vec<LayerUiAction>,
) {
    let filtered_pos = tl
        .filtered_indices
        .iter()
        .position(|&i| i == tl.active_idx)
        .unwrap_or(0);
    let filtered_len = tl.filtered_indices.len();
    let is_scalar_diff = matches!(tl.compare, TimelineCompareMode::ScalarDiff { .. });

    show_active_epoch_header(ui, id, tl, filtered_pos, filtered_len, actions);

    if filtered_len >= 2 {
        show_scrubber_bar(ui, id, tl, filtered_pos, filtered_len, actions);
    }

    if tl.has_cloud_cover_data {
        show_cloud_filter_row(ui, id, tl, actions);
    }

    if let TimelineCompareMode::CrossFade { blend_t, .. } = tl.compare {
        show_cross_fade_slider(ui, id, "tl_blend_t", blend_t, actions, |t| {
            OverlayEdit::Timeline(TimelineEdit::SetBlendT(t))
        });
    } else if is_scalar_diff {
        show_diff_colormap_and_stretch(
            ui,
            id,
            DiffRampControls {
                cmap_salt: "tl_diff_cmap",
                stretch_salt: "tl_diff_stretch",
                colormap: tl.diff_colormap,
                invert_colormap: tl.diff_invert_colormap,
                stretch_min: tl.diff_stretch_min,
                stretch_max: tl.diff_stretch_max,
            },
            actions,
            |colormap, invert| {
                OverlayEdit::Timeline(TimelineEdit::SetDiffColormap { colormap, invert })
            },
            |min, max| OverlayEdit::Timeline(TimelineEdit::SetDiffStretchRange { min, max }),
        );
    }

    // Shared BandMath / QA controls when BandMath-backed (suppressing
    // redundant single-epoch colormap/stretch controls while in ScalarDiff
    // mode, while keeping band labels and QA cloud/shadow masking visible).
    if let Some(ref bm) = tl.band_math {
        show_band_math_controls_with_options(ui, id, bm, !is_scalar_diff, true, actions, |edit| {
            OverlayEdit::Timeline(TimelineEdit::BandMath(edit))
        });
    } else {
        // Shared Single-raster scientific / categorical / NoData controls for
        // non-BandMath timelines (e.g. local dated float DEM / SAR / NDVI folders).
        if !is_scalar_diff {
            if let Some(ref sci) = tl.scientific {
                show_scientific_controls_with(ui, id, sci, actions, |edit| {
                    OverlayEdit::Timeline(TimelineEdit::SingleRaster(edit))
                });
            } else if let Some(cat) = tl.categorical {
                show_categorical_controls_with(ui, id, cat, actions, |edit| {
                    OverlayEdit::Timeline(TimelineEdit::SingleRaster(edit))
                });
            }
        }
        show_nodata_override_controls(
            ui,
            id,
            tl.nodata_override,
            tl.source_nodata,
            tl.is_display,
            actions,
            |edit| OverlayEdit::Timeline(TimelineEdit::SingleRaster(edit)),
        );
    }
}
