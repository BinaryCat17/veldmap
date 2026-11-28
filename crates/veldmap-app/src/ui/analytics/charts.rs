//! Custom `egui::Painter` charts for 1D pixel time-series, multi-polygon
//! temporal series, and single-epoch box-and-whisker zonal distributions
//! (avoiding pinning `egui` upgrades to lagging `egui_plot`).

use eframe::egui;

use crate::analytics::{EpochRowStatus, PixelSeriesResult, ZonalSeriesResult};

use super::super::{ERROR_TEXT_COLOR, SELECTION_ACCENT_COLOR, WARN_TEXT_COLOR};

const SERIES_COLORS: [egui::Color32; 8] = [
    egui::Color32::from_rgb(72, 198, 255),
    egui::Color32::from_rgb(255, 189, 64),
    egui::Color32::from_rgb(76, 240, 148),
    egui::Color32::from_rgb(255, 115, 178),
    egui::Color32::from_rgb(199, 153, 255),
    egui::Color32::from_rgb(255, 242, 102),
    egui::Color32::from_rgb(120, 230, 210),
    egui::Color32::from_rgb(255, 145, 95),
];

const CHART_BG: egui::Color32 = egui::Color32::from_gray(20);
const CHART_GRID: egui::Color32 = egui::Color32::from_gray(44);
const CHART_BORDER: egui::Color32 = egui::Color32::from_gray(72);
const CHART_AXIS_TEXT: egui::Color32 = egui::Color32::from_gray(175);

pub(super) struct ChartInteraction {
    pub(super) hovered_polygon: Option<usize>,
    pub(super) clicked_polygon: Option<usize>,
}

fn series_color(idx: usize) -> egui::Color32 {
    SERIES_COLORS[idx % SERIES_COLORS.len()]
}

fn padded_value_bounds(min_v: f64, max_v: f64) -> (f64, f64) {
    if !(min_v.is_finite() && max_v.is_finite()) {
        return (0.0, 1.0);
    }
    let span = max_v - min_v;
    if span.abs() < 1e-9 {
        let pad = min_v.abs().max(1.0) * 0.1;
        (min_v - pad, max_v + pad)
    } else {
        let pad = span * 0.08;
        (min_v - pad, max_v + pad)
    }
}

fn fmt_axis_value(v: f64) -> String {
    let abs = v.abs();
    if abs >= 1000.0 || (abs > 0.0 && abs < 1e-3) {
        format!("{v:.2e}")
    } else if abs >= 10.0 {
        format!("{v:.1}")
    } else {
        format!("{v:.3}")
    }
}

fn paint_axes_and_grid(
    painter: &egui::Painter,
    plot_rect: egui::Rect,
    y_min: f64,
    y_max: f64,
    x_labels: &[(f32, &str)],
    y_unit: Option<&str>,
) {
    painter.rect_filled(plot_rect, 2.0, CHART_BG);
    let font = egui::FontId::monospace(10.0);

    // 4 horizontal gridlines + Y labels.
    for step in 0..=3 {
        let t = (step as f32) / 3.0;
        let y = plot_rect.bottom() - t * plot_rect.height();
        let val = y_min + f64::from(t) * (y_max - y_min);
        painter.line_segment(
            [
                egui::pos2(plot_rect.left(), y),
                egui::pos2(plot_rect.right(), y),
            ],
            egui::Stroke::new(0.75, CHART_GRID),
        );
        painter.text(
            egui::pos2(plot_rect.left() - 4.0, y),
            egui::Align2::RIGHT_CENTER,
            fmt_axis_value(val),
            font.clone(),
            CHART_AXIS_TEXT,
        );
    }

    if let Some(unit) = y_unit {
        painter.text(
            egui::pos2(plot_rect.left() + 4.0, plot_rect.top() + 3.0),
            egui::Align2::LEFT_TOP,
            unit,
            font.clone(),
            CHART_AXIS_TEXT,
        );
    }

    // X labels along bottom.
    for &(frac, label) in x_labels {
        let x = plot_rect.left() + frac.clamp(0.0, 1.0) * plot_rect.width();
        painter.line_segment(
            [
                egui::pos2(x, plot_rect.top()),
                egui::pos2(x, plot_rect.bottom()),
            ],
            egui::Stroke::new(0.5, CHART_GRID),
        );
        let align = if frac <= 0.05 {
            egui::Align2::LEFT_TOP
        } else if frac >= 0.95 {
            egui::Align2::RIGHT_TOP
        } else {
            egui::Align2::CENTER_TOP
        };
        painter.text(
            egui::pos2(x, plot_rect.bottom() + 3.0),
            align,
            label,
            font.clone(),
            CHART_AXIS_TEXT,
        );
    }

    painter.rect_stroke(
        plot_rect,
        2.0,
        egui::Stroke::new(1.0, CHART_BORDER),
        egui::StrokeKind::Inside,
    );
}

fn x_pos_for_index(idx: usize, count: usize, plot_rect: egui::Rect) -> f32 {
    if count <= 1 {
        plot_rect.center().x
    } else {
        let frac = (idx as f32) / ((count - 1) as f32);
        plot_rect.left() + frac * plot_rect.width()
    }
}

fn y_pos_for_value(val: f64, y_min: f64, y_max: f64, plot_rect: egui::Rect) -> f32 {
    let span = (y_max - y_min).max(1e-12);
    let frac = ((val - y_min) / span).clamp(0.0, 1.0) as f32;
    plot_rect.bottom() - frac * plot_rect.height()
}

/// Render a 1D pixel time-series chart with interactive crosshair tooltip.
pub(super) fn paint_pixel_time_series_chart(
    ui: &mut egui::Ui,
    res: &PixelSeriesResult,
    width: f32,
    height: f32,
) {
    let (outer, response) = ui.allocate_exact_size(
        egui::vec2(width.max(180.0), height.max(96.0)),
        egui::Sense::hover(),
    );
    let painter = ui.painter();
    let plot_rect = egui::Rect::from_min_max(
        egui::pos2(outer.left() + 58.0, outer.top() + 8.0),
        egui::pos2(outer.right() - 10.0, outer.bottom() - 20.0),
    );
    if !plot_rect.is_positive() {
        return;
    }

    let mut min_v = f64::INFINITY;
    let mut max_v = f64::NEG_INFINITY;
    for pt in &res.points {
        if let Some(v) = pt.value
            && v.is_finite()
        {
            min_v = min_v.min(v);
            max_v = max_v.max(v);
        }
    }
    let (y_min, y_max) = padded_value_bounds(min_v, max_v);

    let n = res.points.len();
    let mut x_labels: Vec<(f32, &str)> = Vec::new();
    if n == 1 {
        x_labels.push((0.5, res.points[0].date_label.as_str()));
    } else if n > 1 {
        x_labels.push((0.0, res.points[0].date_label.as_str()));
        if n >= 3 {
            x_labels.push((0.5, res.points[n / 2].date_label.as_str()));
        }
        x_labels.push((1.0, res.points[n - 1].date_label.as_str()));
    }
    paint_axes_and_grid(
        painter,
        plot_rect,
        y_min,
        y_max,
        &x_labels,
        res.unit.as_deref(),
    );

    // Draw polyline across valid points, leaving breaks over masked/nodata/failed dates.
    let line_color = series_color(0);
    let mut prev_pos: Option<egui::Pos2> = None;
    for (idx, pt) in res.points.iter().enumerate() {
        let x = x_pos_for_index(idx, n, plot_rect);
        match (pt.status, pt.value) {
            (EpochRowStatus::Ok, Some(v)) if v.is_finite() => {
                let y = y_pos_for_value(v, y_min, y_max, plot_rect);
                let pos = egui::pos2(x, y);
                if let Some(prev) = prev_pos {
                    painter.line_segment([prev, pos], egui::Stroke::new(2.0, line_color));
                }
                painter.circle_filled(pos, 3.5, line_color);
                prev_pos = Some(pos);
            }
            (EpochRowStatus::SclMasked, _) => {
                prev_pos = None;
                let y = plot_rect.top() + 8.0;
                painter.circle_stroke(
                    egui::pos2(x, y),
                    3.5,
                    egui::Stroke::new(1.5, WARN_TEXT_COLOR),
                );
            }
            (EpochRowStatus::Failed, _) => {
                prev_pos = None;
                let y = plot_rect.bottom() - 8.0;
                painter.circle_filled(egui::pos2(x, y), 3.5, ERROR_TEXT_COLOR);
            }
            _ => {
                prev_pos = None;
                let y = plot_rect.bottom() - 8.0;
                painter.circle_stroke(
                    egui::pos2(x, y),
                    3.0,
                    egui::Stroke::new(1.2, CHART_AXIS_TEXT),
                );
            }
        }
    }

    // Hover crosshair + tooltip.
    if n > 0
        && let Some(hover) = response.hover_pos()
        && plot_rect.contains(hover)
    {
        let nearest = (0..n)
            .min_by(|&a, &b| {
                let da = (x_pos_for_index(a, n, plot_rect) - hover.x).abs();
                let db = (x_pos_for_index(b, n, plot_rect) - hover.x).abs();
                da.total_cmp(&db)
            })
            .unwrap_or(0);
        let x = x_pos_for_index(nearest, n, plot_rect);
        painter.line_segment(
            [
                egui::pos2(x, plot_rect.top()),
                egui::pos2(x, plot_rect.bottom()),
            ],
            egui::Stroke::new(1.0, SELECTION_ACCENT_COLOR),
        );
        let pt = &res.points[nearest];
        let mut tip = format!("{} ({})", pt.date_label, pt.status.label());
        if let Some(v) = pt.value {
            let unit = res.unit.as_deref().unwrap_or("");
            if unit.is_empty() {
                tip.push_str(&format!("\n{}: {v:.4}", res.formula_or_band));
            } else {
                tip.push_str(&format!("\n{}: {v:.4} {unit}", res.formula_or_band));
            }
        }
        if let Some(scl_lbl) = &pt.scl_label {
            tip.push_str(&format!("\nSCL: {scl_lbl}"));
        }
        if let Some(err) = &pt.error {
            tip.push_str(&format!("\nError: {err}"));
        }
        response.on_hover_text(tip);
    }
}

/// Render a multi-polygon temporal mean chart (when `epochs.len() > 1`) or
/// single-epoch horizontal box-and-whisker chart (when `epochs.len() <= 1`),
/// returning hovered/clicked polygon indices for linked chart↔globe highlight.
pub(super) fn paint_zonal_chart(
    ui: &mut egui::Ui,
    res: &ZonalSeriesResult,
    selected_polygon: Option<usize>,
    hovered_polygon: Option<usize>,
    width: f32,
    height: f32,
) -> ChartInteraction {
    if res.epochs.len() > 1 {
        paint_zonal_time_series_chart(ui, res, selected_polygon, hovered_polygon, width, height)
    } else {
        paint_zonal_box_chart(ui, res, selected_polygon, hovered_polygon, width, height)
    }
}

fn paint_zonal_time_series_chart(
    ui: &mut egui::Ui,
    res: &ZonalSeriesResult,
    selected_polygon: Option<usize>,
    hovered_polygon: Option<usize>,
    width: f32,
    height: f32,
) -> ChartInteraction {
    let (outer, response) = ui.allocate_exact_size(
        egui::vec2(width.max(180.0), height.max(100.0)),
        egui::Sense::click(),
    );
    let painter = ui.painter();
    let plot_rect = egui::Rect::from_min_max(
        egui::pos2(outer.left() + 58.0, outer.top() + 8.0),
        egui::pos2(outer.right() - 10.0, outer.bottom() - 20.0),
    );
    if !plot_rect.is_positive() {
        return ChartInteraction {
            hovered_polygon: None,
            clicked_polygon: None,
        };
    }

    let mut min_v = f64::INFINITY;
    let mut max_v = f64::NEG_INFINITY;
    for row in &res.rows {
        if let Some(m) = row.stats.mean
            && m.is_finite()
        {
            min_v = min_v.min(m);
            max_v = max_v.max(m);
        }
    }
    let (y_min, y_max) = padded_value_bounds(min_v, max_v);

    let ep_count = res.epochs.len();
    let mut x_labels: Vec<(f32, &str)> = Vec::new();
    if ep_count >= 2 {
        x_labels.push((0.0, res.epochs[0].date_label.as_str()));
        if ep_count >= 3 {
            x_labels.push((0.5, res.epochs[ep_count / 2].date_label.as_str()));
        }
        x_labels.push((1.0, res.epochs[ep_count - 1].date_label.as_str()));
    }
    paint_axes_and_grid(
        painter,
        plot_rect,
        y_min,
        y_max,
        &x_labels,
        res.unit.as_deref(),
    );

    let active_highlight = hovered_polygon.or(selected_polygon);
    let mut hit_candidates: Vec<(egui::Pos2, usize, usize)> = Vec::new();
    let row_index: std::collections::HashMap<(usize, usize), usize> = res
        .rows
        .iter()
        .enumerate()
        .map(|(idx, r)| ((r.polygon_index, r.epoch_index), idx))
        .collect();

    for (poly_i, poly) in res.polygons.iter().enumerate() {
        let base_col = series_color(poly_i);
        let is_highlighted = active_highlight.is_none_or(|h| h == poly.polygon_index);
        let col = if is_highlighted {
            base_col
        } else {
            egui::Color32::from_rgba_unmultiplied(base_col.r(), base_col.g(), base_col.b(), 70)
        };
        let stroke_w = if active_highlight == Some(poly.polygon_index) {
            2.6
        } else {
            1.6
        };

        let mut prev_pos: Option<egui::Pos2> = None;
        for (ep_pos, ep) in res.epochs.iter().enumerate() {
            let x = x_pos_for_index(ep_pos, ep_count, plot_rect);
            let row = row_index
                .get(&(poly.polygon_index, ep.epoch_index))
                .map(|&row_idx| (row_idx, &res.rows[row_idx]));
            if let Some((row_idx, row)) = row
                && row.status == EpochRowStatus::Ok
                && let Some(mean) = row.stats.mean
                && mean.is_finite()
            {
                let y = y_pos_for_value(mean, y_min, y_max, plot_rect);
                let pos = egui::pos2(x, y);
                if let Some(prev) = prev_pos {
                    painter.line_segment([prev, pos], egui::Stroke::new(stroke_w, col));
                }
                painter.circle_filled(pos, if is_highlighted { 3.2 } else { 2.0 }, col);
                hit_candidates.push((pos, poly.polygon_index, row_idx));
                prev_pos = Some(pos);
            } else {
                prev_pos = None;
            }
        }
    }

    let mut out_hovered = None;
    let mut out_clicked = None;
    if let Some(hover) = response.hover_pos()
        && plot_rect.contains(hover)
        && let Some(&(pos, poly_idx, row_idx)) = hit_candidates
            .iter()
            .min_by(|a, b| a.0.distance_sq(hover).total_cmp(&b.0.distance_sq(hover)))
        && pos.distance(hover) <= 22.0
    {
        out_hovered = Some(poly_idx);
        if response.clicked() {
            out_clicked = Some(poly_idx);
        }
        painter.circle_stroke(pos, 6.0, egui::Stroke::new(1.5, SELECTION_ACCENT_COLOR));
        let row = &res.rows[row_idx];
        let mean_s = row
            .stats
            .mean
            .map_or_else(|| "n/a".to_owned(), |v| format!("{v:.4}"));
        let med_s = row
            .stats
            .median
            .map_or_else(|| "n/a".to_owned(), |v| format!("{v:.4}"));
        response.on_hover_text(format!(
            "{} ({})\nDate: {}\nMean: {} · Median: {}\nValid: {} px · Masked: {} px",
            row.polygon_name,
            row.polygon_id,
            row.date_label,
            mean_s,
            med_s,
            row.stats.valid_px,
            row.stats.scl_masked_px,
        ));
    }

    ChartInteraction {
        hovered_polygon: out_hovered,
        clicked_polygon: out_clicked,
    }
}

fn paint_zonal_box_chart(
    ui: &mut egui::Ui,
    res: &ZonalSeriesResult,
    selected_polygon: Option<usize>,
    hovered_polygon: Option<usize>,
    width: f32,
    height: f32,
) -> ChartInteraction {
    let (outer, response) = ui.allocate_exact_size(
        egui::vec2(width.max(180.0), height.max(100.0)),
        egui::Sense::click(),
    );
    let painter = ui.painter();
    let label_w = 88.0;
    let plot_rect = egui::Rect::from_min_max(
        egui::pos2(outer.left() + label_w, outer.top() + 8.0),
        egui::pos2(outer.right() - 10.0, outer.bottom() - 20.0),
    );
    if !plot_rect.is_positive() {
        return ChartInteraction {
            hovered_polygon: None,
            clicked_polygon: None,
        };
    }

    let mut min_v = f64::INFINITY;
    let mut max_v = f64::NEG_INFINITY;
    for row in &res.rows {
        if let Some(lo) = row.stats.min {
            min_v = min_v.min(lo);
        }
        if let Some(hi) = row.stats.max {
            max_v = max_v.max(hi);
        }
    }
    let (x_min, x_max) = padded_value_bounds(min_v, max_v);
    let x_span = (x_max - x_min).max(1e-12);
    let val_to_x = |v: f64| -> f32 {
        let f = ((v - x_min) / x_span).clamp(0.0, 1.0) as f32;
        plot_rect.left() + f * plot_rect.width()
    };

    painter.rect_filled(plot_rect, 2.0, CHART_BG);
    let font = egui::FontId::monospace(10.0);
    for step in 0..=3 {
        let t = (step as f32) / 3.0;
        let x = plot_rect.left() + t * plot_rect.width();
        let val = x_min + f64::from(t) * x_span;
        painter.line_segment(
            [
                egui::pos2(x, plot_rect.top()),
                egui::pos2(x, plot_rect.bottom()),
            ],
            egui::Stroke::new(0.75, CHART_GRID),
        );
        painter.text(
            egui::pos2(x, plot_rect.bottom() + 3.0),
            egui::Align2::CENTER_TOP,
            fmt_axis_value(val),
            font.clone(),
            CHART_AXIS_TEXT,
        );
    }

    let max_fit_rows = ((plot_rect.height() / 14.0).floor() as usize).clamp(1, 12);
    let visible_rows = res.rows.len().min(max_fit_rows);
    if visible_rows == 0 {
        return ChartInteraction {
            hovered_polygon: None,
            clicked_polygon: None,
        };
    }
    let row_h = plot_rect.height() / (visible_rows as f32);
    let mut out_hovered = None;
    let mut out_clicked = None;
    let mut hover_tip: Option<String> = None;

    for (i, row) in res.rows.iter().take(visible_rows).enumerate() {
        let y_top = plot_rect.top() + (i as f32) * row_h;
        let y_mid = y_top + row_h * 0.5;
        let band_rect = egui::Rect::from_min_max(
            egui::pos2(outer.left(), y_top),
            egui::pos2(plot_rect.right(), y_top + row_h),
        );
        let is_hover = response.hover_pos().is_some_and(|p| band_rect.contains(p));
        let is_sel = selected_polygon == Some(row.polygon_index)
            || hovered_polygon == Some(row.polygon_index)
            || is_hover;
        if is_hover {
            out_hovered = Some(row.polygon_index);
            if response.clicked() {
                out_clicked = Some(row.polygon_index);
            }
            hover_tip = Some(format!(
                "{} ({})\nMean: {} · Median: {}\nMin..Max: {} .. {}\nValid: {} px · Masked: {} px",
                row.polygon_name,
                row.polygon_id,
                row.stats
                    .mean
                    .map_or_else(|| "n/a".to_owned(), |v| format!("{v:.4}")),
                row.stats
                    .median
                    .map_or_else(|| "n/a".to_owned(), |v| format!("{v:.4}")),
                row.stats
                    .min
                    .map_or_else(|| "n/a".to_owned(), |v| format!("{v:.4}")),
                row.stats
                    .max
                    .map_or_else(|| "n/a".to_owned(), |v| format!("{v:.4}")),
                row.stats.valid_px,
                row.stats.scl_masked_px,
            ));
        }
        if is_sel {
            painter.rect_filled(
                band_rect,
                1.0,
                egui::Color32::from_rgba_unmultiplied(255, 200, 64, 24),
            );
        }

        let short_name: String = row.polygon_name.chars().take(12).collect();
        painter.text(
            egui::pos2(plot_rect.left() - 5.0, y_mid),
            egui::Align2::RIGHT_CENTER,
            short_name,
            font.clone(),
            if is_sel {
                SELECTION_ACCENT_COLOR
            } else {
                CHART_AXIS_TEXT
            },
        );

        let col = series_color(i);
        if let (Some(lo), Some(hi), Some(q25), Some(med), Some(q75)) = (
            row.stats.min,
            row.stats.max,
            row.stats.p25,
            row.stats.median,
            row.stats.p75,
        ) {
            // Whisker min..max
            painter.line_segment(
                [
                    egui::pos2(val_to_x(lo), y_mid),
                    egui::pos2(val_to_x(hi), y_mid),
                ],
                egui::Stroke::new(1.2, col),
            );
            // IQR box p25..p75
            let box_half = (row_h * 0.28).clamp(3.0, 7.0);
            let iqr = egui::Rect::from_min_max(
                egui::pos2(val_to_x(q25), y_mid - box_half),
                egui::pos2(val_to_x(q75).max(val_to_x(q25) + 2.0), y_mid + box_half),
            );
            painter.rect_filled(
                iqr,
                1.0,
                egui::Color32::from_rgba_unmultiplied(col.r(), col.g(), col.b(), 110),
            );
            painter.rect_stroke(
                iqr,
                1.0,
                egui::Stroke::new(1.2, col),
                egui::StrokeKind::Inside,
            );
            // Median vertical line
            let mx = val_to_x(med);
            painter.line_segment(
                [
                    egui::pos2(mx, y_mid - box_half),
                    egui::pos2(mx, y_mid + box_half),
                ],
                egui::Stroke::new(2.0, egui::Color32::WHITE),
            );
            // Mean dot
            if let Some(mean) = row.stats.mean {
                painter.circle_filled(
                    egui::pos2(val_to_x(mean), y_mid),
                    3.0,
                    SELECTION_ACCENT_COLOR,
                );
            }
        }
    }

    painter.rect_stroke(
        plot_rect,
        2.0,
        egui::Stroke::new(1.0, CHART_BORDER),
        egui::StrokeKind::Inside,
    );

    if let Some(tip) = hover_tip {
        response.on_hover_text(tip);
    }
    ChartInteraction {
        hovered_polygon: out_hovered,
        clicked_polygon: out_clicked,
    }
}
