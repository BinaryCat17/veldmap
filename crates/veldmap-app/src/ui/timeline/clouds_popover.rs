//! Unified upward-opening **Clouds & Mask** floating popover anchored directly
//! above the Timeline `Clouds & Mask` button (zero jumping drawer!).
//!
//! Combines:
//! 1. `Max Cloud Cover` slider (`0–100%`)
//! 2. 3 plain-English QA mask toggles (`Clouds & Shadows`, `Thin Cirrus`, `Snow / Ice`)
//! 3. `Edge buffer` (`0 m | 20 m | 40 m` for Sentinel-2, `0 m | 30 m | 60 m` for Landsat)
//! 4. Collapsible `"Advanced SCL classes…"` / `"Advanced QA flags…"` disclosure
//! 5. Compact scene telemetry / acquisition count summary.
//!
//! Strictly presentation-only (`ui_forbidden`-compliant).

use eframe::egui;
use veldmap_core::clock::SceneClock;
use veldmap_core::domain::QaMaskSchema;

use crate::ui::shell::TOP_CHROME_OFFSET_PT;
use crate::ui::theme;
use crate::ui::widgets::{compact_button, section_header, track_response_drag_commit};

use super::{TimelineAction, TimelineContext, TimelineQaContext};

const CLOUDS_POPOVER_WIDTH_PT: f32 = 304.0;

/// Plain-English QA toggle definitions `(label, bitmask, tooltip)` for built-in
/// Sentinel-2 SCL and Landsat C2 QA_PIXEL schemas.
pub(crate) fn plain_english_qa_groups(
    schema: &QaMaskSchema,
) -> Option<[(&'static str, u32, &'static str); 3]> {
    match schema.id() {
        "sentinel2_scl" => Some([
            (
                "Clouds & Shadows",
                (1 << 3) | (1 << 8) | (1 << 9),
                "Mask Sentinel-2 SCL classes 3 (Cloud Shadows), 8 (Cloud Medium), and 9 (Cloud High)",
            ),
            (
                "Thin Cirrus",
                1 << 10,
                "Mask Sentinel-2 SCL class 10 (Thin Cirrus)",
            ),
            (
                "Snow / Ice",
                1 << 11,
                "Mask Sentinel-2 SCL class 11 (Snow / Ice)",
            ),
        ]),
        "landsat_qa_pixel" => Some([
            (
                "Clouds & Shadows",
                (1 << 1) | (1 << 3) | (1 << 4),
                "Mask Landsat QA_PIXEL Dilated Cloud (b1), Cloud (b3), and Cloud Shadow (b4)",
            ),
            ("Thin Cirrus", 1 << 2, "Mask Landsat QA_PIXEL Cirrus (b2)"),
            ("Snow / Ice", 1 << 5, "Mask Landsat QA_PIXEL Snow (b5)"),
        ]),
        _ => None,
    }
}

fn dilation_labels_for_schema(schema: &QaMaskSchema) -> [&'static str; 3] {
    match schema.id() {
        "sentinel2_scl" => ["0 m", "20 m", "40 m"],
        "landsat_qa_pixel" => ["0 m", "30 m", "60 m"],
        _ => ["0 px", "1 px", "2 px"],
    }
}

fn toggle_single_qa_bit(
    ui: &mut egui::Ui,
    bit_index: u8,
    label: &str,
    hover: &str,
    bits: &mut u32,
) -> bool {
    if bit_index >= 32 {
        return false;
    }
    let bit = 1u32 << bit_index;
    let mut checked = (*bits & bit) != 0;
    let resp = ui
        .checkbox(&mut checked, egui::RichText::new(label).small())
        .on_hover_text(hover);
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

fn show_qa_mask_section(
    ui: &mut egui::Ui,
    qa: &TimelineQaContext,
    actions: &mut Vec<TimelineAction>,
) {
    ui.horizontal(|ui| {
        let mut enabled = qa.mask_enabled;
        if ui
            .checkbox(
                &mut enabled,
                egui::RichText::new("Pixel Quality Mask").small().strong(),
            )
            .on_hover_text(format!(
                "Apply {} pixel quality masking to imagery, probing, and analytics",
                qa.schema.name()
            ))
            .changed()
        {
            actions.push(TimelineAction::SetQaMaskEnabled {
                layer_id: qa.layer_id,
                is_catalog: qa.is_catalog,
                enabled,
            });
        }
        if qa.mask_enabled
            && (qa.mask_bits != qa.default_mask_bits || qa.snow_user_overridden)
            && ui
                .with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    compact_button(ui, "Default")
                        .on_hover_text("Reset QA mask classes to recipe defaults")
                        .clicked()
                })
                .inner
        {
            actions.push(TimelineAction::SetQaMaskBits {
                layer_id: qa.layer_id,
                is_catalog: qa.is_catalog,
                mask_bits: qa.default_mask_bits,
            });
        }
    });

    ui.add_enabled_ui(qa.mask_enabled, |ui| {
        let mut bits = qa.mask_bits;
        let mut bits_changed = false;

        if let Some(groups) = plain_english_qa_groups(&qa.schema) {
            for (label, group_mask, tip) in groups {
                let mut checked = (bits & group_mask) == group_mask;
                let partial = !checked && (bits & group_mask) != 0;
                if ui
                    .add(
                        egui::Checkbox::new(&mut checked, egui::RichText::new(label).small())
                            .indeterminate(partial),
                    )
                    .on_hover_text(tip)
                    .changed()
                {
                    if checked {
                        bits |= group_mask;
                    } else {
                        bits &= !group_mask;
                    }
                    bits_changed = true;
                }
            }
        } else {
            // Custom/unknown QA schema fallback: show quick-toggle entries directly.
            match &qa.schema {
                QaMaskSchema::ClassIndexMask { classes, .. } => {
                    for c in classes.iter().filter(|c| c.quick_toggle) {
                        bits_changed |= toggle_single_qa_bit(
                            ui,
                            c.value,
                            &format!("{} {}", c.value, c.label),
                            &format!("Class {}: {}", c.value, c.label),
                            &mut bits,
                        );
                    }
                }
                QaMaskSchema::BitfieldMask { bits: defs, .. } => {
                    for b in defs.iter().filter(|b| b.quick_toggle) {
                        bits_changed |= toggle_single_qa_bit(
                            ui,
                            b.bit,
                            &format!("b{} {}", b.bit, b.label),
                            &format!("Bit {}: {}", b.bit, b.label),
                            &mut bits,
                        );
                    }
                }
            }
        }

        ui.add_space(4.0);
        // Edge buffer (`0 m | 20 m | 40 m` for S2, `0 m | 30 m | 60 m` for Landsat).
        let dilation_labels = dilation_labels_for_schema(&qa.schema);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            ui.label(
                egui::RichText::new("Edge buffer")
                    .small()
                    .color(theme::TEXT_MUTED),
            )
            .on_hover_text(
                "Expand cloud/shadow/snow QA mask at native QA resolution to clean hazy cloud fringes",
            );
            for (px, label) in dilation_labels.into_iter().enumerate() {
                let px_u8 = px as u8;
                let active = qa.dilation_px == px_u8;
                if ui
                    .add(
                        egui::Button::new(egui::RichText::new(label).small().color(if active {
                            theme::TEXT_PRIMARY
                        } else {
                            theme::TEXT_MUTED
                        }))
                        .selected(active)
                        .min_size(egui::vec2(42.0, 22.0)),
                    )
                    .clicked()
                    && !active
                {
                    actions.push(TimelineAction::SetQaDilationPx {
                        layer_id: qa.layer_id,
                        is_catalog: qa.is_catalog,
                        dilation_px: px_u8,
                    });
                }
            }
        });

        ui.add_space(2.0);
        // Collapsible advanced individual class/bit controls for power users.
        let adv_title = match qa.schema.id() {
            "sentinel2_scl" => "Advanced SCL classes…",
            "landsat_qa_pixel" => "Advanced QA flags…",
            _ => match &qa.schema {
                QaMaskSchema::ClassIndexMask { .. } => "Advanced QA classes…",
                QaMaskSchema::BitfieldMask { .. } => "Advanced QA flags…",
            },
        };
        egui::CollapsingHeader::new(egui::RichText::new(adv_title).small().color(theme::TEXT_MUTED))
            .id_salt(("timeline_clouds_adv_qa", qa.layer_id))
            .default_open(false)
            .show(ui, |ui| match &qa.schema {
                QaMaskSchema::ClassIndexMask { classes, .. } => {
                    for c in classes {
                        bits_changed |= toggle_single_qa_bit(
                            ui,
                            c.value,
                            &format!("{} {}", c.value, c.label),
                            &format!("Class {}: {}", c.value, c.label),
                            &mut bits,
                        );
                    }
                }
                QaMaskSchema::BitfieldMask { bits: defs, .. } => {
                    for b in defs {
                        bits_changed |= toggle_single_qa_bit(
                            ui,
                            b.bit,
                            &format!("b{} {}", b.bit, b.label),
                            &format!(
                                "Bit {} (0x{:04X}): {}",
                                b.bit,
                                1u32.checked_shl(u32::from(b.bit)).unwrap_or(0),
                                b.label
                            ),
                            &mut bits,
                        );
                    }
                }
            });

        if bits_changed {
            actions.push(TimelineAction::SetQaMaskBits {
                layer_id: qa.layer_id,
                is_catalog: qa.is_catalog,
                mask_bits: bits,
            });
        }
    });
}

/// Render the upward-anchored floating **Clouds & Mask** popover directly above
/// `anchor_btn_resp` so toggling it never moves the Timeline dock or button.
pub(super) fn show_clouds_mask_popover(
    ctx: &egui::Context,
    anchor_btn_resp: &egui::Response,
    popup_id: egui::Id,
    viewport_rect: egui::Rect,
    clock: SceneClock,
    context: &TimelineContext,
    actions: &mut Vec<TimelineAction>,
) {
    let left_x = (anchor_btn_resp.rect.right() - CLOUDS_POPOVER_WIDTH_PT).clamp(
        viewport_rect.left() + 8.0,
        (viewport_rect.right() - CLOUDS_POPOVER_WIDTH_PT - 8.0).max(viewport_rect.left() + 8.0),
    );
    let anchor_y = (anchor_btn_resp.rect.top() - 8.0).max(viewport_rect.top() + 48.0);
    let max_body_h = (anchor_y - (viewport_rect.top() + TOP_CHROME_OFFSET_PT + 24.0)).max(160.0);

    egui::Popup::new(
        popup_id,
        ctx.clone(),
        egui::PopupAnchor::Position(egui::pos2(left_x, anchor_y)),
        anchor_btn_resp.layer_id,
    )
    .open_memory(None)
    .align(egui::RectAlign::TOP_START)
    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
    .frame(
        egui::Frame::NONE
            .fill(theme::POPUP_MENU_BG)
            .stroke(egui::Stroke::new(1.0, theme::HAIRLINE_BORDER_STRONG))
            .corner_radius(theme::RADIUS_CARD)
            .inner_margin(egui::Margin::same(10)),
    )
    .width(CLOUDS_POPOVER_WIDTH_PT)
    .show(|ui| {
        ui.set_max_height(max_body_h);
        egui::ScrollArea::vertical()
            .id_salt("timeline_clouds_mask_scroll")
            .max_height(max_body_h)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                section_header(ui, "CLOUDS & MASK");
                ui.add_space(2.0);
                ui.separator();
                ui.add_space(4.0);

                let mut has_prev_section = false;

                // 1. Max Cloud Cover slider (0–100%) when the active layer carries cloud metadata.
                if context.has_cloud_cover_data
                    && let Some((layer_id, is_catalog)) = context.active_temporal_layer
                {
                    let mut max_cc = context.max_cloud_cover.unwrap_or(80.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new("Max Cloud Cover")
                                .small()
                                .color(theme::TEXT_PRIMARY),
                        );
                        let slider_resp = ui.add(
                            egui::Slider::new(&mut max_cc, 0.0..=100.0)
                                .step_by(5.0)
                                .suffix("%")
                                .fixed_decimals(0),
                        );
                        if let Some(commit) =
                            track_response_drag_commit(ui, ("ribbon_cloud", layer_id), &slider_resp)
                                .into_commit()
                        {
                            actions.push(TimelineAction::SetMaxCloudCover {
                                layer_id,
                                is_catalog,
                                max_cloud_cover: max_cc,
                                commit,
                            });
                        }
                    });
                    has_prev_section = true;
                }

                // 2. Unified plain-English QA mask toggles + Edge buffer + Advanced disclosure.
                if let Some(qa) = &context.qa {
                    if has_prev_section {
                        ui.add_space(4.0);
                        ui.separator();
                        ui.add_space(4.0);
                    }
                    show_qa_mask_section(ui, qa, actions);
                    has_prev_section = true;
                }

                // 3. Ref A quick offsets when Compare mode is active.
                if clock.comparison().is_some() {
                    if has_prev_section {
                        ui.add_space(4.0);
                        ui.separator();
                        ui.add_space(4.0);
                    }
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        ui.label(
                            egui::RichText::new("Ref A:")
                                .small()
                                .color(theme::TEXT_MUTED),
                        );
                        for (lbl, delta) in [("-30d", -30), ("-7d", -7), ("+7d", 7), ("+30d", 30)] {
                            if compact_button(ui, lbl).clicked() {
                                actions.push(TimelineAction::StepEpochADays(delta));
                            }
                        }
                    });
                    has_prev_section = true;
                }

                // 4. Compact single-line scene streaming status & discovered pass count.
                let mut summary_parts = Vec::new();
                if let Some(status) = &context.scene_status {
                    summary_parts.push(status.clone());
                }
                let tick_count = context.ticks.len();
                if tick_count > 0 {
                    summary_parts.push(format!(
                        "{tick_count} acquisition{}",
                        if tick_count == 1 { "" } else { "s" }
                    ));
                }
                if !summary_parts.is_empty() {
                    if has_prev_section {
                        ui.add_space(4.0);
                        ui.separator();
                        ui.add_space(2.0);
                    }
                    let summary_line = summary_parts.join(" · ");
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(&summary_line)
                                .small()
                                .color(theme::TEXT_MUTED),
                        )
                        .truncate(),
                    )
                    .on_hover_text(summary_line);
                }
            });
    });
}
