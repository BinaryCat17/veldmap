//! Optional translucent logical-coordinate grid overlay painted onto the exact
//! screenshot capture frame so AI agents and developers can read logical `(x, y)`
//! click coordinates directly off a captured PNG.

use eframe::egui;

use super::protocol::{MAX_GRID_STEP, MIN_GRID_STEP};

/// Paint a crisp logical-coordinate grid across the full root viewport in
/// [`egui::Order::Debug`] so it sits above panels, floating windows, and HUDs.
pub(super) fn paint_coordinate_grid(ctx: &egui::Context, requested_step_pt: u32) {
    let step_u32 = requested_step_pt.clamp(MIN_GRID_STEP, MAX_GRID_STEP);
    let step = step_u32 as f32;
    let rect = ctx.content_rect();
    if !rect.is_finite() || rect.width() <= 0.0 || rect.height() <= 0.0 {
        return;
    }

    let painter = ctx.layer_painter(egui::LayerId::new(
        egui::Order::Debug,
        egui::Id::unique("veldmap_dev_remote_grid_overlay"),
    ));

    let line_stroke =
        egui::Stroke::new(1.0, egui::Color32::from_rgba_unmultiplied(0, 230, 255, 110));
    let label_bg = egui::Color32::from_rgba_unmultiplied(10, 14, 20, 210);
    let label_fg = egui::Color32::from_rgb(130, 245, 255);
    let font = egui::FontId::monospace(10.0);

    // Vertical lines + top-edge X labels.
    let mut x = (rect.min.x / step).ceil() * step;
    while x <= rect.max.x {
        painter.line_segment(
            [egui::pos2(x, rect.min.y), egui::pos2(x, rect.max.y)],
            line_stroke,
        );
        let text = format!("{}", x.round() as i32);
        let galley = painter.layout_no_wrap(text, font.clone(), label_fg);
        let pos = egui::pos2(
            (x + 2.0).min(rect.max.x - galley.size().x - 2.0),
            rect.min.y + 2.0,
        );
        let bg_rect = egui::Rect::from_min_size(
            pos - egui::vec2(1.0, 1.0),
            galley.size() + egui::vec2(2.0, 2.0),
        );
        painter.rect_filled(bg_rect, 2.0, label_bg);
        painter.galley(pos, galley, label_fg);
        x += step;
    }

    // Horizontal lines + left-edge Y labels.
    let mut y = (rect.min.y / step).ceil() * step;
    while y <= rect.max.y {
        painter.line_segment(
            [egui::pos2(rect.min.x, y), egui::pos2(rect.max.x, y)],
            line_stroke,
        );
        if y > rect.min.y + 14.0 {
            let text = format!("{}", y.round() as i32);
            let galley = painter.layout_no_wrap(text, font.clone(), label_fg);
            let pos = egui::pos2(
                rect.min.x + 2.0,
                (y + 2.0).min(rect.max.y - galley.size().y - 2.0),
            );
            let bg_rect = egui::Rect::from_min_size(
                pos - egui::vec2(1.0, 1.0),
                galley.size() + egui::vec2(2.0, 2.0),
            );
            painter.rect_filled(bg_rect, 2.0, label_bg);
            painter.galley(pos, galley, label_fg);
        }
        y += step;
    }
}
