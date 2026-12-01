//! Presentation-only `egui::Painter` renderer for screen-space projected and
//! de-collided vector feature labels ([`ProjectedVectorLabel`]).

use eframe::egui;

use crate::vectors::{EditHandleKind, ProjectedEditHandle, ProjectedVectorLabel};

use super::{HUD_INK_PRIMARY, HUD_PANEL_BG};

const LABEL_PAD_X_PT: f32 = 5.0;
const LABEL_PAD_Y_PT: f32 = 2.0;

/// Paint de-collided vector labels inside `viewport_rect` using crisp dark
/// translucent pills with subtle layer-colored borders.
pub(crate) fn paint_vector_labels(
    painter: &egui::Painter,
    viewport_rect: egui::Rect,
    labels: &[ProjectedVectorLabel],
) {
    if labels.is_empty() {
        return;
    }
    let clipped = painter.with_clip_rect(viewport_rect);
    for label in labels {
        let font_id = egui::FontId::proportional(label.font_size_pt);
        let galley = clipped.layout_no_wrap(label.text.clone(), font_id, HUD_INK_PRIMARY);
        let text_size = galley.size();
        let center = egui::pos2(label.screen_pos[0], label.screen_pos[1]);
        let pill_rect = egui::Rect::from_center_size(
            center,
            egui::vec2(
                text_size.x + LABEL_PAD_X_PT * 2.0,
                text_size.y + LABEL_PAD_Y_PT * 2.0,
            ),
        );
        let border_color = egui::Color32::from_rgba_unmultiplied(
            label.accent_rgb[0],
            label.accent_rgb[1],
            label.accent_rgb[2],
            150,
        );
        clipped.rect_filled(pill_rect, 4.0, HUD_PANEL_BG);
        clipped.rect_stroke(
            pill_rect,
            4.0,
            egui::Stroke::new(1.0, border_color),
            egui::StrokeKind::Inside,
        );
        let text_pos = egui::pos2(center.x - text_size.x * 0.5, center.y - text_size.y * 0.5);
        clipped.galley(text_pos, galley, HUD_INK_PRIMARY);
    }
}

/// Paint interactive vertex handles (squares) and edge-midpoint insertion
/// handles (translucent circles) inside `viewport_rect` during boundary
/// editing.
pub(crate) fn paint_edit_handles(
    painter: &egui::Painter,
    viewport_rect: egui::Rect,
    handles: &[ProjectedEditHandle],
) {
    if handles.is_empty() {
        return;
    }
    let clipped = painter.with_clip_rect(viewport_rect);
    for handle in handles {
        let center = egui::pos2(handle.screen_pos[0], handle.screen_pos[1]);
        match handle.kind {
            EditHandleKind::Midpoint { .. } => {
                clipped.circle_filled(
                    center,
                    4.5,
                    egui::Color32::from_rgba_unmultiplied(36, 200, 140, 150),
                );
                clipped.circle_stroke(
                    center,
                    4.5,
                    egui::Stroke::new(1.2, egui::Color32::from_rgb(12, 22, 32)),
                );
            }
            EditHandleKind::Vertex { .. } => {
                let half = if handle.dragging {
                    6.0
                } else if handle.selected {
                    5.5
                } else {
                    4.5
                };
                let rect = egui::Rect::from_center_size(center, egui::vec2(half * 2.0, half * 2.0));
                let fill = if handle.dragging || handle.selected {
                    egui::Color32::from_rgb(255, 205, 64)
                } else {
                    egui::Color32::from_rgb(245, 250, 248)
                };
                clipped.rect_filled(rect, 2.0, fill);
                clipped.rect_stroke(
                    rect,
                    2.0,
                    egui::Stroke::new(1.5, egui::Color32::from_rgb(16, 124, 88)),
                    egui::StrokeKind::Outside,
                );
            }
        }
    }
}
