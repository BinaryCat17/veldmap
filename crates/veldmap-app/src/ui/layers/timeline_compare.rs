//! Dual-epoch comparison controls for multi-temporal `Timeline` cards:
//! Single / Diff (B−A) / Cross-Fade mode selector, reference epoch picker,
//! cross-fade `blend_t` slider, and scalar diff colormap + stretch controls.

use eframe::egui;

use crate::layers::{LayerId, OverlayEdit, TimelineCompareMode, TimelineEdit, TimelineSummary};
use crate::ui::widgets::{paint_colormap_ramp, track_response_drag_commit};

use super::LayerUiAction;
use super::style_controls::{MinMaxEvent, show_colormap_picker, show_min_max_drag};
use super::timeline_card::show_epoch_load_badge;

fn show_diff_colormap_and_stretch(
    ui: &mut egui::Ui,
    id: LayerId,
    tl: &TimelineSummary,
    actions: &mut Vec<LayerUiAction>,
) {
    show_colormap_picker(
        ui,
        ("tl_diff_cmap", id),
        tl.diff_colormap,
        tl.diff_invert_colormap,
        |colormap, invert| {
            actions.push(LayerUiAction::edit_raster(
                id,
                OverlayEdit::Timeline(TimelineEdit::SetDiffColormap { colormap, invert }),
            ));
        },
    );

    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width().max(80.0), 8.0),
        egui::Sense::hover(),
    );
    paint_colormap_ramp(
        ui.painter(),
        rect,
        tl.diff_colormap,
        tl.diff_invert_colormap,
        32,
    );

    if let MinMaxEvent::Drag { min, max, commit } = show_min_max_drag(
        ui,
        ("tl_diff_stretch", id),
        tl.diff_stretch_min,
        tl.diff_stretch_max,
        None,
    ) && (max - min).abs() > 1e-9
    {
        actions.push(LayerUiAction::edit_raster_drag(
            id,
            OverlayEdit::Timeline(TimelineEdit::SetDiffStretchRange { min, max }),
            commit,
        ));
    }
}

pub(super) fn show_compare_mode_controls(
    ui: &mut egui::Ui,
    id: LayerId,
    tl: &TimelineSummary,
    is_scalar_diff: bool,
    actions: &mut Vec<LayerUiAction>,
) {
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Mode").small());
        let is_single = matches!(tl.compare, TimelineCompareMode::Single);
        if ui
            .selectable_label(is_single, egui::RichText::new("Single").small())
            .clicked()
            && !is_single
        {
            actions.push(LayerUiAction::edit_raster(
                id,
                OverlayEdit::Timeline(TimelineEdit::SetCompareMode(TimelineCompareMode::Single)),
            ));
        }
        if tl.supports_scalar_diff
            && ui
                .selectable_label(is_scalar_diff, egui::RichText::new("Diff (B−A)").small())
                .on_hover_text("Dual-epoch GPU scalar difference (Active B minus Reference A)")
                .clicked()
            && !is_scalar_diff
        {
            let ref_idx = tl.compare.ref_idx().unwrap_or(tl.active_idx);
            actions.push(LayerUiAction::edit_raster(
                id,
                OverlayEdit::Timeline(TimelineEdit::SetCompareMode(
                    TimelineCompareMode::ScalarDiff { ref_idx },
                )),
            ));
        }
        if tl.supports_cross_fade {
            let is_cf = matches!(tl.compare, TimelineCompareMode::CrossFade { .. });
            if ui
                .selectable_label(is_cf, egui::RichText::new("Cross-Fade").small())
                .on_hover_text(
                    "0%-bleed-through GPU RGB cross-fade between Reference A and Active B",
                )
                .clicked()
                && !is_cf
            {
                let ref_idx = tl.compare.ref_idx().unwrap_or(tl.active_idx);
                actions.push(LayerUiAction::edit_raster(
                    id,
                    OverlayEdit::Timeline(TimelineEdit::SetCompareMode(
                        TimelineCompareMode::CrossFade {
                            ref_idx,
                            blend_t: 0.5,
                        },
                    )),
                ));
            }
        }
        let is_swipe = matches!(tl.compare, TimelineCompareMode::EpochSwipe { .. });
        if ui
            .selectable_label(is_swipe, egui::RichText::new("Swipe A↔B").small())
            .on_hover_text("Zero-extra-VRAM split-screen swipe comparing Reference A and Active B")
            .clicked()
            && !is_swipe
        {
            let ref_idx = tl.compare.ref_idx().unwrap_or(tl.active_idx);
            actions.push(LayerUiAction::edit_raster(
                id,
                OverlayEdit::Timeline(TimelineEdit::SetCompareMode(
                    TimelineCompareMode::EpochSwipe { ref_idx },
                )),
            ));
        }
    });

    // Reference epoch (Epoch A) selector when comparing.
    if let Some(ref_idx) = tl.compare.ref_idx() {
        let ref_epoch = tl.epochs.get(ref_idx);
        let ref_label = ref_epoch.map_or("Epoch A", |e| e.date_label.as_str());
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Ref (A)").small());
            egui::ComboBox::from_id_salt(("tl_ref_epoch", id))
                .selected_text(egui::RichText::new(ref_label).small())
                .width(136.0)
                .show_ui(ui, |ui| {
                    for &ep_idx in &tl.filtered_indices {
                        if let Some(ep) = tl.epochs.get(ep_idx) {
                            let label = match ep.cloud_cover {
                                Some(cc) => format!("{} ({cc:.0}%)", ep.date_label),
                                None => ep.date_label.clone(),
                            };
                            let selected = ep_idx == ref_idx;
                            let is_active = ep_idx == tl.active_idx;
                            ui.add_enabled_ui(!is_active, |ui| {
                                if ui.selectable_label(selected, label).clicked() && !selected {
                                    let next_mode = match tl.compare {
                                        TimelineCompareMode::ScalarDiff { .. } => {
                                            TimelineCompareMode::ScalarDiff { ref_idx: ep_idx }
                                        }
                                        TimelineCompareMode::CrossFade { blend_t, .. } => {
                                            TimelineCompareMode::CrossFade {
                                                ref_idx: ep_idx,
                                                blend_t,
                                            }
                                        }
                                        TimelineCompareMode::EpochSwipe { .. } => {
                                            TimelineCompareMode::EpochSwipe { ref_idx: ep_idx }
                                        }
                                        TimelineCompareMode::Single => TimelineCompareMode::Single,
                                    };
                                    actions.push(LayerUiAction::edit_raster(
                                        id,
                                        OverlayEdit::Timeline(TimelineEdit::SetCompareMode(
                                            next_mode,
                                        )),
                                    ));
                                }
                            });
                        }
                    }
                });
            if let Some(ep) = ref_epoch {
                show_epoch_load_badge(
                    ui,
                    id,
                    ref_idx,
                    ep.load_state,
                    ep.error
                        .as_deref()
                        .unwrap_or("reference epoch failed to open"),
                    actions,
                );
            }
        });
    }

    // Cross-fade blend slider.
    if let TimelineCompareMode::CrossFade { mut blend_t, .. } = tl.compare {
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("A ↔ B").small());
            let r = ui.add(
                egui::Slider::new(&mut blend_t, 0.0..=1.0)
                    .fixed_decimals(2)
                    .trailing_fill(true),
            );
            if let Some(commit) =
                track_response_drag_commit(ui, ("tl_blend_t", id), &r).into_commit()
            {
                actions.push(LayerUiAction::edit_raster_drag(
                    id,
                    OverlayEdit::Timeline(TimelineEdit::SetBlendT(blend_t)),
                    commit,
                ));
            }
        });
    }

    // Diff colormap & stretch range.
    if is_scalar_diff {
        show_diff_colormap_and_stretch(ui, id, tl, actions);
    }
}
