//! Zero-dependency crisp `16×16` monochrome geometric icons painted directly
//! with `egui::Painter`.

use eframe::egui;

/// Geometric icon glyphs available across the VeldMap workstation chrome.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "Stage 2B icon kit consumed by Stage 2C unified Layers and Inspector cards"
    )
)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum IconKind {
    Layers,
    Plus,
    Minus,
    Inspector,
    Eye,
    EyeOff,
    Trash,
    Zoom,
    Edit,
    Measure,
    Swipe,
    Select,
    Settings,
    Help,
    Search,
    Map,
    ChevronUp,
    ChevronDown,
    Network,
    Close,
    Timeline,
    Table,
    Chart,
    Save,
    File,
    Undo,
    Redo,
    Star,
    More,
}

/// Paint a crisp monochrome geometric icon centered inside `rect` on `painter`.
pub(crate) fn paint_icon(
    painter: &egui::Painter,
    rect: egui::Rect,
    kind: IconKind,
    color: egui::Color32,
) {
    let side = rect.width().min(rect.height()).max(8.0);
    let c = rect.center();
    let u = side / 16.0;
    let pt = |x: f32, y: f32| egui::pos2(c.x + (x - 8.0) * u, c.y + (y - 8.0) * u);
    let stroke = egui::Stroke::new((1.4 * u).clamp(1.1, 2.2), color);
    let thin = egui::Stroke::new((1.15 * u).clamp(1.0, 1.8), color);

    match kind {
        IconKind::Layers => {
            // Top diamond + two stacked chevrons beneath.
            painter.add(egui::Shape::closed_line(
                vec![pt(8.0, 2.2), pt(14.0, 5.5), pt(8.0, 8.8), pt(2.0, 5.5)],
                stroke,
            ));
            painter.add(egui::Shape::line(
                vec![pt(2.4, 8.8), pt(8.0, 11.8), pt(13.6, 8.8)],
                stroke,
            ));
            painter.add(egui::Shape::line(
                vec![pt(2.4, 11.6), pt(8.0, 14.4), pt(13.6, 11.6)],
                stroke,
            ));
        }
        IconKind::Plus => {
            painter.line_segment([pt(8.0, 3.0), pt(8.0, 13.0)], stroke);
            painter.line_segment([pt(3.0, 8.0), pt(13.0, 8.0)], stroke);
        }
        IconKind::Minus => {
            painter.line_segment([pt(3.0, 8.0), pt(13.0, 8.0)], stroke);
        }
        IconKind::Inspector => {
            // Split right-sidebar frame with two detail lines.
            let frame = egui::Rect::from_min_max(pt(2.2, 2.8), pt(13.8, 13.2));
            painter.rect_stroke(frame, 1.8 * u, stroke, egui::StrokeKind::Inside);
            painter.line_segment([pt(9.0, 3.2), pt(9.0, 12.8)], thin);
            painter.line_segment([pt(10.6, 6.0), pt(12.4, 6.0)], thin);
            painter.line_segment([pt(10.6, 9.0), pt(12.4, 9.0)], thin);
        }
        IconKind::Eye => {
            painter.add(egui::Shape::line(
                vec![
                    pt(1.8, 8.0),
                    pt(4.5, 4.6),
                    pt(8.0, 3.8),
                    pt(11.5, 4.6),
                    pt(14.2, 8.0),
                ],
                stroke,
            ));
            painter.add(egui::Shape::line(
                vec![
                    pt(1.8, 8.0),
                    pt(4.5, 11.4),
                    pt(8.0, 12.2),
                    pt(11.5, 11.4),
                    pt(14.2, 8.0),
                ],
                stroke,
            ));
            painter.circle_filled(pt(8.0, 8.0), 2.0 * u, color);
        }
        IconKind::EyeOff => {
            painter.add(egui::Shape::line(
                vec![
                    pt(2.0, 8.0),
                    pt(5.0, 4.8),
                    pt(8.0, 4.2),
                    pt(11.0, 4.8),
                    pt(14.0, 8.0),
                ],
                thin,
            ));
            painter.add(egui::Shape::line(
                vec![pt(4.5, 11.2), pt(8.0, 12.0), pt(11.5, 11.2)],
                thin,
            ));
            painter.line_segment([pt(2.6, 13.4), pt(13.4, 2.6)], stroke);
        }
        IconKind::Trash => {
            painter.line_segment([pt(3.0, 4.5), pt(13.0, 4.5)], stroke);
            painter.line_segment([pt(6.2, 2.8), pt(9.8, 2.8)], stroke);
            let body = egui::Rect::from_min_max(pt(4.2, 4.8), pt(11.8, 13.4));
            painter.rect_stroke(body, 1.2 * u, stroke, egui::StrokeKind::Inside);
            painter.line_segment([pt(6.8, 6.8), pt(6.8, 11.4)], thin);
            painter.line_segment([pt(9.2, 6.8), pt(9.2, 11.4)], thin);
        }
        IconKind::Zoom => {
            // Focus / target reticle.
            painter.circle_stroke(pt(8.0, 8.0), 4.4 * u, stroke);
            painter.circle_filled(pt(8.0, 8.0), 1.4 * u, color);
            painter.line_segment([pt(8.0, 1.8), pt(8.0, 4.0)], thin);
            painter.line_segment([pt(8.0, 12.0), pt(8.0, 14.2)], thin);
            painter.line_segment([pt(1.8, 8.0), pt(4.0, 8.0)], thin);
            painter.line_segment([pt(12.0, 8.0), pt(14.2, 8.0)], thin);
        }
        IconKind::Edit => {
            // Polygon boundary with distinct corner vertex handles.
            let v0 = pt(3.2, 5.2);
            let v1 = pt(11.6, 3.0);
            let v2 = pt(13.2, 11.4);
            let v3 = pt(4.6, 13.0);
            painter.add(egui::Shape::closed_line(vec![v0, v1, v2, v3], thin));
            for v in [v0, v1, v2, v3] {
                painter.rect_filled(
                    egui::Rect::from_center_size(v, egui::vec2(3.0 * u, 3.0 * u)),
                    0.5 * u,
                    color,
                );
            }
        }
        IconKind::Measure => {
            // Crisp horizontal ruler with alternating graduation tick marks.
            let body = egui::Rect::from_min_max(pt(1.6, 5.2), pt(14.4, 11.2));
            painter.rect_stroke(body, 1.0 * u, stroke, egui::StrokeKind::Inside);
            for (x, tick_len) in [(4.0, 2.8), (6.0, 1.8), (8.0, 3.0), (10.0, 1.8), (12.0, 2.8)] {
                painter.line_segment([pt(x, 5.4), pt(x, 5.4 + tick_len)], thin);
            }
        }
        IconKind::Swipe => {
            // Vertical split curtain with opposing left/right chevrons.
            painter.line_segment([pt(8.0, 2.0), pt(8.0, 14.0)], stroke);
            painter.add(egui::Shape::line(
                vec![pt(5.4, 5.4), pt(2.6, 8.0), pt(5.4, 10.6)],
                stroke,
            ));
            painter.add(egui::Shape::line(
                vec![pt(10.6, 5.4), pt(13.4, 8.0), pt(10.6, 10.6)],
                stroke,
            ));
        }
        IconKind::Select => {
            // Crisp pointer arrow.
            painter.add(egui::Shape::closed_line(
                vec![
                    pt(4.0, 2.4),
                    pt(4.0, 13.0),
                    pt(6.9, 10.1),
                    pt(9.4, 13.6),
                    pt(11.0, 12.6),
                    pt(8.5, 9.2),
                    pt(12.2, 9.2),
                ],
                stroke,
            ));
        }
        IconKind::Settings => {
            // Precision gear: inner ring + 8 radial teeth.
            painter.circle_stroke(pt(8.0, 8.0), 2.3 * u, stroke);
            painter.circle_stroke(pt(8.0, 8.0), 4.7 * u, thin);
            for idx in 0..8 {
                let a = (idx as f32) * std::f32::consts::FRAC_PI_4;
                let (s, cs) = a.sin_cos();
                let p0 = egui::pos2(c.x + cs * 4.5 * u, c.y + s * 4.5 * u);
                let p1 = egui::pos2(c.x + cs * 6.4 * u, c.y + s * 6.4 * u);
                painter.line_segment([p0, p1], stroke);
            }
        }
        IconKind::Help => {
            painter.circle_stroke(pt(8.0, 8.0), 5.8 * u, stroke);
            painter.add(egui::Shape::line(
                vec![
                    pt(6.2, 6.2),
                    pt(6.8, 5.0),
                    pt(8.2, 4.7),
                    pt(9.5, 5.4),
                    pt(9.5, 6.8),
                    pt(8.0, 8.0),
                    pt(8.0, 9.3),
                ],
                stroke,
            ));
            painter.circle_filled(pt(8.0, 11.4), 0.9 * u, color);
        }
        IconKind::Search => {
            painter.circle_stroke(pt(6.8, 6.8), 4.0 * u, stroke);
            painter.line_segment([pt(9.8, 9.8), pt(13.6, 13.6)], stroke);
        }
        IconKind::Map => {
            // Three-panel folded map.
            painter.add(egui::Shape::closed_line(
                vec![
                    pt(2.2, 4.0),
                    pt(6.0, 2.6),
                    pt(10.0, 4.2),
                    pt(13.8, 2.8),
                    pt(13.8, 12.0),
                    pt(10.0, 13.4),
                    pt(6.0, 11.8),
                    pt(2.2, 13.2),
                ],
                stroke,
            ));
            painter.line_segment([pt(6.0, 2.8), pt(6.0, 11.8)], thin);
            painter.line_segment([pt(10.0, 4.2), pt(10.0, 13.2)], thin);
        }
        IconKind::ChevronUp => {
            painter.add(egui::Shape::line(
                vec![pt(3.5, 10.2), pt(8.0, 5.6), pt(12.5, 10.2)],
                stroke,
            ));
        }
        IconKind::ChevronDown => {
            painter.add(egui::Shape::line(
                vec![pt(3.5, 5.8), pt(8.0, 10.4), pt(12.5, 5.8)],
                stroke,
            ));
        }
        IconKind::Network => {
            // Signal dot + two concentric arcs.
            painter.circle_filled(pt(8.0, 12.2), 1.3 * u, color);
            painter.add(egui::Shape::line(
                vec![pt(5.2, 9.4), pt(8.0, 7.8), pt(10.8, 9.4)],
                stroke,
            ));
            painter.add(egui::Shape::line(
                vec![pt(2.8, 6.8), pt(8.0, 4.2), pt(13.2, 6.8)],
                stroke,
            ));
        }
        IconKind::Close => {
            painter.line_segment([pt(4.0, 4.0), pt(12.0, 12.0)], stroke);
            painter.line_segment([pt(12.0, 4.0), pt(4.0, 12.0)], stroke);
        }
        IconKind::Timeline => {
            painter.line_segment([pt(2.2, 8.0), pt(13.8, 8.0)], stroke);
            painter.line_segment([pt(4.4, 5.2), pt(4.4, 10.8)], thin);
            painter.line_segment([pt(11.6, 5.2), pt(11.6, 10.8)], thin);
            painter.circle_filled(pt(8.0, 8.0), 2.1 * u, color);
        }
        IconKind::Table => {
            let frame = egui::Rect::from_min_max(pt(2.2, 3.0), pt(13.8, 13.0));
            painter.rect_stroke(frame, 1.5 * u, stroke, egui::StrokeKind::Inside);
            painter.line_segment([pt(2.4, 6.4), pt(13.6, 6.4)], thin);
            painter.line_segment([pt(2.4, 9.8), pt(13.6, 9.8)], thin);
            painter.line_segment([pt(6.4, 6.4), pt(6.4, 12.8)], thin);
        }
        IconKind::Chart => {
            painter.line_segment([pt(2.4, 2.8), pt(2.4, 13.2)], thin);
            painter.line_segment([pt(2.4, 13.2), pt(13.8, 13.2)], thin);
            painter.add(egui::Shape::line(
                vec![pt(3.6, 10.6), pt(6.4, 7.2), pt(9.2, 9.0), pt(13.0, 4.2)],
                stroke,
            ));
        }
        IconKind::Save => {
            let body = egui::Rect::from_min_max(pt(2.6, 2.6), pt(13.4, 13.4));
            painter.rect_stroke(body, 1.5 * u, stroke, egui::StrokeKind::Inside);
            let slot = egui::Rect::from_min_max(pt(5.0, 2.8), pt(10.6, 6.4));
            painter.rect_stroke(slot, 0.8 * u, thin, egui::StrokeKind::Inside);
            let label = egui::Rect::from_min_max(pt(4.8, 8.8), pt(11.2, 13.2));
            painter.rect_stroke(label, 0.8 * u, thin, egui::StrokeKind::Inside);
        }
        IconKind::File => {
            painter.add(egui::Shape::closed_line(
                vec![
                    pt(3.6, 2.4),
                    pt(9.6, 2.4),
                    pt(12.6, 5.4),
                    pt(12.6, 13.6),
                    pt(3.6, 13.6),
                ],
                stroke,
            ));
            painter.add(egui::Shape::line(
                vec![pt(9.4, 2.6), pt(9.4, 5.6), pt(12.4, 5.6)],
                thin,
            ));
        }
        IconKind::Undo => {
            // Left-pointing arrowhead + curved return shaft.
            painter.add(egui::Shape::line(
                vec![pt(6.2, 3.6), pt(3.0, 6.6), pt(6.2, 9.6)],
                stroke,
            ));
            painter.add(egui::Shape::line(
                vec![
                    pt(3.4, 6.6),
                    pt(9.6, 6.6),
                    pt(12.0, 7.6),
                    pt(12.8, 9.6),
                    pt(12.0, 11.6),
                    pt(9.6, 12.6),
                    pt(6.2, 12.6),
                ],
                stroke,
            ));
        }
        IconKind::Redo => {
            // Right-pointing arrowhead + curved return shaft.
            painter.add(egui::Shape::line(
                vec![pt(9.8, 3.6), pt(13.0, 6.6), pt(9.8, 9.6)],
                stroke,
            ));
            painter.add(egui::Shape::line(
                vec![
                    pt(12.6, 6.6),
                    pt(6.4, 6.6),
                    pt(4.0, 7.6),
                    pt(3.2, 9.6),
                    pt(4.0, 11.6),
                    pt(6.4, 12.6),
                    pt(9.8, 12.6),
                ],
                stroke,
            ));
        }
        IconKind::Star => {
            // Crisp 5-point bookmark star outline.
            let mut pts = Vec::with_capacity(10);
            for i in 0..10 {
                let angle =
                    -std::f32::consts::FRAC_PI_2 + (i as f32) * (std::f32::consts::PI / 5.0);
                let r = if i % 2 == 0 { 6.0 } else { 2.6 };
                let (s, cs) = angle.sin_cos();
                pts.push(pt(8.0 + cs * r, 8.2 + s * r));
            }
            painter.add(egui::Shape::closed_line(pts, stroke));
        }
        IconKind::More => {
            // Three horizontal ellipsis dots for card overflow menus.
            for x in [4.0, 8.0, 12.0] {
                painter.circle_filled(pt(x, 8.0), 1.3 * u, color);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use eframe::egui;

    use super::{IconKind, paint_icon};
    use crate::ui::test_harness::HeadlessUiHarness;

    #[test]
    fn all_24_geometric_icons_paint_clean_shapes() {
        let all = [
            IconKind::Layers,
            IconKind::Plus,
            IconKind::Minus,
            IconKind::Inspector,
            IconKind::Eye,
            IconKind::EyeOff,
            IconKind::Trash,
            IconKind::Zoom,
            IconKind::Edit,
            IconKind::Measure,
            IconKind::Swipe,
            IconKind::Select,
            IconKind::Settings,
            IconKind::Help,
            IconKind::Search,
            IconKind::Map,
            IconKind::ChevronUp,
            IconKind::ChevronDown,
            IconKind::Network,
            IconKind::Close,
            IconKind::Timeline,
            IconKind::Table,
            IconKind::Chart,
            IconKind::Save,
            IconKind::File,
            IconKind::Undo,
            IconKind::Redo,
            IconKind::Star,
            IconKind::More,
        ];
        let mut harness = HeadlessUiHarness::desktop();
        let frame = harness.run_frame(Vec::new(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                for kind in all {
                    let (rect, _) =
                        ui.allocate_exact_size(egui::vec2(16.0, 16.0), egui::Sense::hover());
                    paint_icon(ui.painter(), rect, kind, egui::Color32::WHITE);
                }
            });
        });
        assert!(
            frame.output.shapes.len() >= all.len(),
            "expected painted shapes for all {} icons, got {}",
            all.len(),
            frame.output.shapes.len()
        );
    }
}
