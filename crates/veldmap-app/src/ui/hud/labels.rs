//! Presentation-only `egui::Painter` renderer for screen-space projected and
//! de-collided vector feature labels ([`ProjectedVectorLabel`]).

use eframe::egui;

use crate::measure::ProjectedMeasureOverlay;
use crate::ui::theme;
use crate::vectors::{
    EDIT_SNAP_CLOSE_RADIUS_PT, EditHandleKind, ProjectedEditHandle, ProjectedVectorLabel,
};

const LABEL_PAD_X_PT: f32 = 5.0;
const LABEL_PAD_Y_PT: f32 = 2.0;
const MEASURE_CASING_COLOR: egui::Color32 = egui::Color32::from_rgba_premultiplied(9, 12, 18, 224);
const MEASURE_CORE_COLOR: egui::Color32 = egui::Color32::from_rgb(230, 252, 255);
const MEASURE_ACCENT_CYAN: egui::Color32 = egui::Color32::from_rgb(56, 224, 255);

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
        let galley = clipped.layout_no_wrap(label.text.clone(), font_id, theme::TEXT_PRIMARY);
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
        clipped.rect_filled(pill_rect, 4.0, theme::GLASS_PANEL_BG);
        clipped.rect_stroke(
            pill_rect,
            4.0,
            egui::Stroke::new(1.0, border_color),
            egui::StrokeKind::Inside,
        );
        let text_pos = egui::pos2(center.x - text_size.x * 0.5, center.y - text_size.y * 0.5);
        clipped.galley(text_pos, galley, theme::TEXT_PRIMARY);
    }
}

/// Paint interactive vertex handles (squares), edge-midpoint insertion handles
/// (translucent circles), and the first-vertex snap-to-close ring inside
/// `viewport_rect` during boundary editing.
pub(crate) fn paint_edit_handles(
    painter: &egui::Painter,
    viewport_rect: egui::Rect,
    handles: &[ProjectedEditHandle],
    hover_pos: Option<egui::Pos2>,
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
            EditHandleKind::DraftCloseAnchor => {
                let snapped =
                    hover_pos.is_some_and(|hp| hp.distance(center) <= EDIT_SNAP_CLOSE_RADIUS_PT);
                if snapped {
                    clipped.circle_filled(center, 10.5, theme::ACCENT_PRIMARY.gamma_multiply(0.24));
                    clipped.circle_stroke(
                        center,
                        10.5,
                        egui::Stroke::new(2.0, theme::ACCENT_PRIMARY),
                    );
                    clipped.circle_filled(center, 4.5, egui::Color32::from_rgb(255, 215, 80));
                    clipped.circle_stroke(
                        center,
                        4.5,
                        egui::Stroke::new(1.5, egui::Color32::from_rgb(12, 22, 32)),
                    );
                } else {
                    clipped.circle_stroke(
                        center,
                        7.0,
                        egui::Stroke::new(1.5, theme::ACCENT_PRIMARY.gamma_multiply(0.8)),
                    );
                    clipped.circle_filled(center, 3.0, egui::Color32::from_rgb(245, 250, 248));
                }
            }
        }
    }
}

fn paint_dashed_segment(
    painter: &egui::Painter,
    from: egui::Pos2,
    to: egui::Pos2,
    dash_pt: f32,
    gap_pt: f32,
    casing_stroke: egui::Stroke,
    core_stroke: egui::Stroke,
) {
    let delta = to - from;
    let total = delta.length();
    if !total.is_finite() || total <= 1.0 {
        return;
    }
    let dir = delta / total;
    let step = (dash_pt + gap_pt).max(1.0);
    let mut t = 0.0_f32;
    while t < total {
        let end = (t + dash_pt).min(total);
        let a = from + dir * t;
        let b = from + dir * end;
        painter.line_segment([a, b], casing_stroke);
        painter.line_segment([a, b], core_stroke);
        t += step;
    }
}

fn paint_measure_distance_pill(
    painter: &egui::Painter,
    viewport_rect: egui::Rect,
    center: egui::Pos2,
    text: &str,
    border_color: egui::Color32,
) {
    let font_id = egui::FontId::monospace(10.5);
    let galley = painter.layout_no_wrap(text.to_owned(), font_id, theme::TEXT_PRIMARY);
    let text_size = galley.size();
    let pad_x = 5.0;
    let pad_y = 2.0;
    let half_w = text_size.x * 0.5 + pad_x;
    let half_h = text_size.y * 0.5 + pad_y;
    let clamped_x = center.x.clamp(
        viewport_rect.left() + half_w + 4.0,
        (viewport_rect.right() - half_w - 4.0).max(viewport_rect.left() + half_w + 4.0),
    );
    let clamped_y = center.y.clamp(
        viewport_rect.top() + half_h + 4.0,
        (viewport_rect.bottom() - half_h - 4.0).max(viewport_rect.top() + half_h + 4.0),
    );
    let clamped_center = egui::pos2(clamped_x, clamped_y);
    let pill_rect =
        egui::Rect::from_center_size(clamped_center, egui::vec2(half_w * 2.0, half_h * 2.0));
    painter.rect_filled(pill_rect, 4.0, MEASURE_CASING_COLOR);
    painter.rect_stroke(
        pill_rect,
        4.0,
        egui::Stroke::new(1.0, border_color),
        egui::StrokeKind::Inside,
    );
    let text_pos = egui::pos2(
        clamped_center.x - text_size.x * 0.5,
        clamped_center.y - text_size.y * 0.5,
    );
    painter.galley(text_pos, galley, theme::TEXT_PRIMARY);
}

/// Paint high-contrast dark-cased Measure tool vertex dots, live dashed
/// rubber-band cursor segment + distance badge, and per-segment midpoint
/// distance pills inside `viewport_rect`.
pub(crate) fn paint_measure_overlay(
    painter: &egui::Painter,
    viewport_rect: egui::Rect,
    overlay: &ProjectedMeasureOverlay,
) {
    if overlay.vertices.is_empty()
        && overlay.segment_labels.is_empty()
        && overlay.rubber_band.is_none()
    {
        return;
    }
    let clipped = painter.with_clip_rect(viewport_rect);

    // 1. Live dashed dark-cased rubber-band from last vertex to cursor.
    if let Some(ref rb) = overlay.rubber_band {
        let from = egui::pos2(rb.from_screen[0], rb.from_screen[1]);
        let to = egui::pos2(rb.to_screen[0], rb.to_screen[1]);
        if let Some(close_pt) = rb.close_to_screen {
            let close_pos = egui::pos2(close_pt[0], close_pt[1]);
            paint_dashed_segment(
                &clipped,
                to,
                close_pos,
                5.0,
                5.0,
                egui::Stroke::new(3.5, MEASURE_CASING_COLOR.gamma_multiply(0.65)),
                egui::Stroke::new(1.5, MEASURE_ACCENT_CYAN.gamma_multiply(0.65)),
            );
        }
        paint_dashed_segment(
            &clipped,
            from,
            to,
            7.0,
            5.0,
            egui::Stroke::new(4.5, MEASURE_CASING_COLOR),
            egui::Stroke::new(2.0, MEASURE_CORE_COLOR),
        );
    }

    // 2. Dark-cased circular vertex markers.
    for &pos in &overlay.vertices {
        let center = egui::pos2(pos[0], pos[1]);
        clipped.circle_filled(center, 5.0, MEASURE_CASING_COLOR);
        clipped.circle_filled(center, 3.0, MEASURE_CORE_COLOR);
        clipped.circle_stroke(center, 3.0, egui::Stroke::new(1.0, MEASURE_ACCENT_CYAN));
    }

    // 3. Per-segment midpoint distance pills (>= 48 pt segments).
    for seg in &overlay.segment_labels {
        paint_measure_distance_pill(
            &clipped,
            viewport_rect,
            egui::pos2(seg.screen_pos[0], seg.screen_pos[1]),
            &seg.text,
            theme::HAIRLINE_BORDER_STRONG,
        );
    }

    // 4. Live rubber-band distance badge.
    if let Some(ref rb) = overlay.rubber_band {
        paint_measure_distance_pill(
            &clipped,
            viewport_rect,
            egui::pos2(rb.badge_pos[0], rb.badge_pos[1]),
            &rb.label,
            MEASURE_ACCENT_CYAN,
        );
    }
}
