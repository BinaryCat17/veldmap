//! Band Math / RGB Composite layer-card controls (colormap, reflectance stretch,
//! gamma, formula/unit notices, and data-driven [`QaMaskSchema`] mask toggles).

use eframe::egui;
use veldmap_core::domain::QaMaskSchema;

use crate::format;
use crate::layers::{BandMathEdit, BandMathSummary, LayerId, OverlayEdit};
use crate::ui::widgets::{small_mono, track_response_drag_commit};
use crate::ui::{WARN_TEXT_COLOR, theme};

use super::LayerUiAction;
use super::style_controls::{
    MinMaxEvent, show_colormap_picker, show_min_max_drag, show_min_max_drag_labeled,
};

fn toggle_mask_bit(
    ui: &mut egui::Ui,
    bit_index: u8,
    label: &str,
    hover: Option<String>,
    bits: &mut u32,
) -> bool {
    if bit_index >= 32 {
        return false;
    }
    let bit = 1u32 << bit_index;
    let mut checked = (*bits & bit) != 0;
    let resp = ui.checkbox(&mut checked, egui::RichText::new(label).small());
    let resp = if let Some(tip) = hover {
        resp.on_hover_text(tip)
    } else {
        resp
    };
    if resp.changed() {
        if checked {
            *bits |= bit;
        } else {
            *bits &= !bit;
        }
        true
    } else {
        false
    }
}

/// Render live Band Math styling, stretch, and QA mask controls inside a
/// raster layer card.
pub(in crate::ui) fn show_band_math_controls(
    ui: &mut egui::Ui,
    layer_id: LayerId,
    bm: &BandMathSummary,
    actions: &mut Vec<LayerUiAction>,
) {
    show_band_math_controls_with_options(
        ui,
        layer_id,
        bm,
        true,
        true,
        actions,
        OverlayEdit::BandMath,
    );
}

fn rgb_channels_differ(min: [f64; 3], max: [f64; 3]) -> bool {
    (min[0] - min[1]).abs() > 1e-12
        || (min[0] - min[2]).abs() > 1e-12
        || (max[0] - max[1]).abs() > 1e-12
        || (max[0] - max[2]).abs() > 1e-12
}

fn show_rgb_stretch_controls(
    ui: &mut egui::Ui,
    layer_id: LayerId,
    bm: &BandMathSummary,
    actions: &mut Vec<LayerUiAction>,
    wrap_edit: &mut impl FnMut(BandMathEdit) -> OverlayEdit,
) {
    let mut gamma = bm.rgb_gamma;
    let channels_differ = rgb_channels_differ(bm.rgb_min, bm.rgb_max);
    let toggle_id = ui.scope_id().with(("bm_rgb_unlinked", layer_id));
    let mut unlinked = ui.data_mut(|d| *d.get_temp_mut_or(toggle_id, channels_differ));
    if channels_differ && !unlinked {
        unlinked = true;
        ui.data_mut(|d| d.insert_temp(toggle_id, true));
    }

    ui.horizontal(|ui| {
        let resp = ui
            .checkbox(
                &mut unlinked,
                egui::RichText::new("Per-channel R/G/B").small(),
            )
            .on_hover_text(
                "Unlink R, G, and B stretch ranges to adjust each channel independently",
            );
        if resp.changed() {
            ui.data_mut(|d| d.insert_temp(toggle_id, unlinked));
            if !unlinked && channels_differ {
                actions.push(LayerUiAction::edit_raster(
                    layer_id,
                    wrap_edit(BandMathEdit::SetRgbStretch {
                        min: [bm.rgb_min[0]; 3],
                        max: [bm.rgb_max[0]; 3],
                        gamma,
                    }),
                ));
            }
        }
        if unlinked
            && ui
                .small_button("Reset")
                .on_hover_text("Reset RGB stretch and gamma to default")
                .clicked()
        {
            actions.push(LayerUiAction::edit_raster(
                layer_id,
                wrap_edit(BandMathEdit::ResetStretch),
            ));
        }
    });

    if unlinked {
        const CHANNELS: [(&str, &str, egui::Color32); 3] = [
            ("R", "bm_rgb_drag_r", egui::Color32::from_rgb(220, 90, 90)),
            ("G", "bm_rgb_drag_g", egui::Color32::from_rgb(90, 200, 110)),
            ("B", "bm_rgb_drag_b", egui::Color32::from_rgb(100, 155, 235)),
        ];
        for (ch, (label, salt, color)) in CHANNELS.into_iter().enumerate() {
            if let MinMaxEvent::Drag {
                min: lo,
                max: hi,
                commit,
            } = show_min_max_drag_labeled(
                ui,
                (salt, layer_id),
                Some((label, color)),
                bm.rgb_min[ch],
                bm.rgb_max[ch],
                None,
            ) {
                let mut next_min = bm.rgb_min;
                let mut next_max = bm.rgb_max;
                next_min[ch] = lo;
                next_max[ch] = hi;
                actions.push(LayerUiAction::edit_raster_drag(
                    layer_id,
                    wrap_edit(BandMathEdit::SetRgbStretch {
                        min: next_min,
                        max: next_max,
                        gamma,
                    }),
                    commit,
                ));
            }
        }
    } else {
        match show_min_max_drag(
            ui,
            ("bm_rgb_drag", layer_id),
            bm.rgb_min[0],
            bm.rgb_max[0],
            Some("Reset RGB stretch and gamma to default"),
        ) {
            MinMaxEvent::None => {}
            MinMaxEvent::Drag {
                min: lo,
                max: hi,
                commit,
            } => {
                actions.push(LayerUiAction::edit_raster_drag(
                    layer_id,
                    wrap_edit(BandMathEdit::SetRgbStretch {
                        min: [lo; 3],
                        max: [hi; 3],
                        gamma,
                    }),
                    commit,
                ));
            }
            MinMaxEvent::Reset => {
                actions.push(LayerUiAction::edit_raster(
                    layer_id,
                    wrap_edit(BandMathEdit::ResetStretch),
                ));
            }
        }
    }
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Gamma").small());
        let r_g = ui.add(
            egui::Slider::new(&mut gamma, 0.4..=2.5)
                .fixed_decimals(2)
                .show_value(true),
        );
        if let Some(commit) =
            track_response_drag_commit(ui, ("bm_gamma_drag", layer_id), &r_g).into_commit()
        {
            actions.push(LayerUiAction::edit_raster_drag(
                layer_id,
                wrap_edit(BandMathEdit::SetRgbStretch {
                    min: bm.rgb_min,
                    max: bm.rgb_max,
                    gamma,
                }),
                commit,
            ));
        }
    });
}

pub(in crate::ui) fn show_qa_mask_controls(
    ui: &mut egui::Ui,
    layer_id: LayerId,
    bm: &BandMathSummary,
    actions: &mut Vec<LayerUiAction>,
    wrap_edit: &mut impl FnMut(BandMathEdit) -> OverlayEdit,
) {
    let default_bits = bm.qa_schema.default_masked_bits();
    let header_title = format!("{} Mask", bm.qa_schema.name());
    ui.separator();
    ui.horizontal(|ui| {
        let mut enabled = bm.qa_mask_enabled;
        if ui
            .checkbox(
                &mut enabled,
                egui::RichText::new(&header_title).small().strong(),
            )
            .changed()
        {
            actions.push(LayerUiAction::edit_raster(
                layer_id,
                wrap_edit(BandMathEdit::SetQaMaskEnabled(enabled)),
            ));
        }
        if enabled && bm.qa_mask_bits != default_bits && ui.small_button("Default").clicked() {
            actions.push(LayerUiAction::edit_raster(
                layer_id,
                wrap_edit(BandMathEdit::SetQaMaskBits(default_bits)),
            ));
        }
    });
    if !bm.qa_mask_enabled {
        return;
    }

    let mut bits = bm.qa_mask_bits;
    let mut changed = false;
    let (entries, other_heading): (Vec<(u8, String, String, bool)>, &str) = match &bm.qa_schema {
        QaMaskSchema::ClassIndexMask { classes, .. } => (
            classes
                .iter()
                .map(|c| {
                    (
                        c.value,
                        format!("{} {}", c.value, c.label),
                        format!("Class {}: {}", c.value, c.label),
                        c.quick_toggle,
                    )
                })
                .collect(),
            "Other Classes",
        ),
        QaMaskSchema::BitfieldMask { bits: defs, .. } => (
            defs.iter()
                .map(|b| {
                    (
                        b.bit,
                        format!("b{} {}", b.bit, b.label),
                        format!(
                            "Bit {} (mask 0x{:04X}): {}",
                            b.bit,
                            1u32.checked_shl(u32::from(b.bit)).unwrap_or(0),
                            b.label
                        ),
                        b.quick_toggle,
                    )
                })
                .collect(),
            "Other Flags",
        ),
    };

    ui.horizontal_wrapped(|ui| {
        for (idx, short, tip, quick) in &entries {
            if *quick {
                changed |= toggle_mask_bit(ui, *idx, short, Some(tip.clone()), &mut bits);
            }
        }
    });
    let has_other = entries.iter().any(|(_, _, _, quick)| !*quick);
    if has_other {
        egui::CollapsingHeader::new(egui::RichText::new(other_heading).small())
            .id_salt(("bm_qa_other", layer_id))
            .default_open(false)
            .show(ui, |ui| {
                for (idx, short, tip, quick) in &entries {
                    if !*quick {
                        changed |= toggle_mask_bit(ui, *idx, short, Some(tip.clone()), &mut bits);
                    }
                }
            });
    }
    if changed {
        actions.push(LayerUiAction::edit_raster(
            layer_id,
            wrap_edit(BandMathEdit::SetQaMaskBits(bits)),
        ));
    }
}

/// Render Band Math input summaries, optional single-epoch colormap/stretch
/// controls (`show_style_controls = false` suppresses redundant single-epoch
/// ramps when a Timeline layer is in `ScalarDiff` mode), and data-driven QA
/// mask toggles, wrapping every emitted [`BandMathEdit`] via `wrap_edit`.
pub(in crate::ui) fn show_band_math_controls_with_options(
    ui: &mut egui::Ui,
    layer_id: LayerId,
    bm: &BandMathSummary,
    show_style_controls: bool,
    show_qa_controls: bool,
    actions: &mut Vec<LayerUiAction>,
    mut wrap_edit: impl FnMut(BandMathEdit) -> OverlayEdit,
) {
    if bm.is_scalar && !bm.formula_display.is_empty() {
        ui.label(small_mono(&bm.formula_display).color(theme::TEXT_MUTED));
    }
    for input in &bm.inputs {
        let gsd = input
            .source_pixel_size_m
            .map(|(mx, my)| format!(" · {}", format::format_source_pixel_size(mx, my)))
            .unwrap_or_default();
        ui.weak(egui::RichText::new(format!("{}: {}{gsd}", input.slot_name, input.label)).small());
    }
    if let Some(qa_label) = &bm.qa_label {
        ui.weak(egui::RichText::new(format!("Mask: {qa_label}")).small());
    }
    if let Some(warn) = &bm.unit_warning {
        ui.colored_label(WARN_TEXT_COLOR, egui::RichText::new(warn).small());
    }

    if show_style_controls && bm.is_scalar {
        show_colormap_picker(
            ui,
            ("bm_colormap", layer_id),
            bm.colormap,
            bm.invert_colormap,
            |colormap, invert| {
                actions.push(LayerUiAction::edit_raster(
                    layer_id,
                    wrap_edit(BandMathEdit::SetColormap { colormap, invert }),
                ));
            },
        );
        match show_min_max_drag(
            ui,
            ("bm_stretch_drag", layer_id),
            bm.stretch_min,
            bm.stretch_max,
            Some("Reset stretch to recipe default"),
        ) {
            MinMaxEvent::None => {}
            MinMaxEvent::Drag { min, max, commit } => {
                actions.push(LayerUiAction::edit_raster_drag(
                    layer_id,
                    wrap_edit(BandMathEdit::SetStretchRange { min, max }),
                    commit,
                ));
            }
            MinMaxEvent::Reset => {
                actions.push(LayerUiAction::edit_raster(
                    layer_id,
                    wrap_edit(BandMathEdit::ResetStretch),
                ));
            }
        }
    } else if show_style_controls {
        show_rgb_stretch_controls(ui, layer_id, bm, actions, &mut wrap_edit);
    }

    if show_qa_controls && bm.has_qa {
        show_qa_mask_controls(ui, layer_id, bm, actions, &mut wrap_edit);
    }
}
