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

#[derive(Default)]
pub(in crate::ui) struct ChartInteraction {
    pub(in crate::ui) hovered_polygon: Option<usize>,
    pub(in crate::ui) clicked_polygon: Option<usize>,
}

pub(in crate::ui) fn series_color(idx: usize) -> egui::Color32 {
    SERIES_COLORS[idx % SERIES_COLORS.len()]
}

pub(in crate::ui) fn fmt_opt_4(v: Option<f64>) -> String {
    v.map_or_else(|| "—".to_owned(), |x| format!("{x:.4}"))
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

fn allocate_chart_frame(
    ui: &mut egui::Ui,
    width: f32,
    height: f32,
    left_pad: f32,
    has_unit: bool,
    sense: egui::Sense,
) -> Option<(egui::Rect, egui::Response, egui::Painter, egui::Rect)> {
    let (outer, response) =
        ui.allocate_exact_size(egui::vec2(width.max(120.0), height.max(96.0)), sense);
    let painter = ui.painter_at(outer);
    let top_pad = if has_unit { 15.0 } else { 8.0 };
    let plot_rect = egui::Rect::from_min_max(
        egui::pos2(outer.left() + left_pad, outer.top() + top_pad),
        egui::pos2(outer.right() - 10.0, outer.bottom() - 20.0),
    );
    plot_rect
        .is_positive()
        .then_some((outer, response, painter, plot_rect))
}

/// Build up to 3 X-axis date ticks placed at each label's exact plotted
/// fractional position (`idx / (n - 1)`), omitting the middle tick on narrow
/// viewports to avoid horizontal collisions.
fn build_date_x_labels<'a>(labels: &[&'a str], plot_width: f32) -> Vec<(f32, &'a str)> {
    let n = labels.len();
    let mut out = Vec::new();
    if n == 1 {
        out.push((0.5, labels[0]));
    } else if n > 1 {
        out.push((0.0, labels[0]));
        if n >= 3 && plot_width >= 190.0 {
            let mid = n / 2;
            let frac = (mid as f32) / ((n - 1) as f32);
            out.push((frac, labels[mid]));
        }
        out.push((1.0, labels[n - 1]));
    }
    out
}

fn paint_axes_and_grid(
    painter: &egui::Painter,
    outer: egui::Rect,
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

    // Place unit label in the top header band above `plot_rect` so it never
    // overlaps plotted points or top-edge `QaMasked` markers.
    if let Some(unit) = y_unit {
        painter.text(
            egui::pos2(plot_rect.left(), outer.top() + 1.0),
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
pub(in crate::ui) fn paint_pixel_time_series_chart(
    ui: &mut egui::Ui,
    res: &PixelSeriesResult,
    width: f32,
    height: f32,
) {
    let Some((outer, response, painter, plot_rect)) = allocate_chart_frame(
        ui,
        width,
        height,
        62.0,
        res.unit.is_some(),
        egui::Sense::hover(),
    ) else {
        return;
    };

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
    let date_labels: Vec<&str> = res.points.iter().map(|p| p.date_label.as_str()).collect();
    let x_labels = build_date_x_labels(&date_labels, plot_rect.width());
    paint_axes_and_grid(
        &painter,
        outer,
        plot_rect,
        y_min,
        y_max,
        &x_labels,
        res.unit.as_deref(),
    );

    // Draw polyline across valid points, leaving breaks over masked/nodata/failed dates.
    let line_color = series_color(0);
    let dot_r = if n > 20 { 2.2 } else { 3.5 };
    let nodata_r = if n > 20 { 2.0 } else { 3.0 };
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
                painter.circle_filled(pos, dot_r, line_color);
                prev_pos = Some(pos);
            }
            (EpochRowStatus::QaMasked, _) => {
                prev_pos = None;
                let y = plot_rect.top() + 8.0;
                painter.circle_stroke(
                    egui::pos2(x, y),
                    dot_r,
                    egui::Stroke::new(1.5, WARN_TEXT_COLOR),
                );
            }
            (EpochRowStatus::Failed, _) => {
                prev_pos = None;
                let y = plot_rect.bottom() - 8.0;
                painter.circle_filled(egui::pos2(x, y), dot_r, ERROR_TEXT_COLOR);
            }
            _ => {
                prev_pos = None;
                let y = plot_rect.bottom() - 8.0;
                painter.circle_stroke(
                    egui::pos2(x, y),
                    nodata_r,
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
        if let Some(qa_lbl) = &pt.qa_label {
            tip.push_str(&format!("\nQA: {qa_lbl}"));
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
pub(in crate::ui) fn paint_zonal_chart(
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

fn find_zonal_row(
    res: &ZonalSeriesResult,
    poly_count: usize,
    ep_pos: usize,
    ep_index: usize,
    poly_pos: usize,
    poly_index: usize,
) -> Option<(usize, &crate::analytics::PolygonEpochRow)> {
    // Fast O(1) dense layout lookup (matches `run_zonal_series_job` row order).
    let guess = ep_pos.saturating_mul(poly_count).saturating_add(poly_pos);
    if let Some(row) = res.rows.get(guess)
        && row.polygon_index == poly_index
        && row.epoch_index == ep_index
    {
        return Some((guess, row));
    }
    res.rows
        .iter()
        .enumerate()
        .find(|(_, r)| r.polygon_index == poly_index && r.epoch_index == ep_index)
}

fn paint_zonal_time_series_chart(
    ui: &mut egui::Ui,
    res: &ZonalSeriesResult,
    selected_polygon: Option<usize>,
    hovered_polygon: Option<usize>,
    width: f32,
    height: f32,
) -> ChartInteraction {
    let Some((outer, response, painter, plot_rect)) = allocate_chart_frame(
        ui,
        width,
        height,
        62.0,
        res.unit.is_some(),
        egui::Sense::click(),
    ) else {
        return ChartInteraction::default();
    };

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
    let date_labels: Vec<&str> = res.epochs.iter().map(|e| e.date_label.as_str()).collect();
    let x_labels = build_date_x_labels(&date_labels, plot_rect.width());
    paint_axes_and_grid(
        &painter,
        outer,
        plot_rect,
        y_min,
        y_max,
        &x_labels,
        res.unit.as_deref(),
    );

    let active_highlight = hovered_polygon.or(selected_polygon);
    let poly_count = res.polygons.len();
    let mut hit_candidates: Vec<(egui::Pos2, usize, usize)> = Vec::new();

    // Paint dimmed series first, then active highlighted series last so it stays on top.
    let mut draw_order: Vec<usize> = (0..poly_count).collect();
    if let Some(active_idx) = active_highlight {
        draw_order.sort_by_key(|&i| usize::from(res.polygons[i].polygon_index == active_idx));
    }

    // Track per-epoch amber QA-masked pass indicators along the top strip so
    // masked/cloudy passes never look like unexplained missing chart data.
    let mut qa_masked_epochs: Vec<(usize, usize, usize)> = Vec::new();

    for poly_pos in draw_order {
        let poly = &res.polygons[poly_pos];
        let base_col = series_color(poly.polygon_index);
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
            let row = find_zonal_row(
                res,
                poly_count,
                ep_pos,
                ep.epoch_index,
                poly_pos,
                poly.polygon_index,
            );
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
                let dot_r = match (is_highlighted, ep_count > 20) {
                    (true, true) => 2.6,
                    (true, false) => 3.2,
                    (false, true) => 1.6,
                    (false, false) => 2.0,
                };
                painter.circle_filled(pos, dot_r, col);
                hit_candidates.push((pos, poly.polygon_index, row_idx));
                prev_pos = Some(pos);
            } else {
                if let Some((row_idx, row)) = row
                    && row.status == EpochRowStatus::QaMasked
                    && is_highlighted
                    && !qa_masked_epochs.iter().any(|&(e, _, _)| e == ep_pos)
                {
                    qa_masked_epochs.push((ep_pos, poly.polygon_index, row_idx));
                }
                prev_pos = None;
            }
        }
    }

    for &(ep_pos, poly_idx, row_idx) in &qa_masked_epochs {
        let x = x_pos_for_index(ep_pos, ep_count, plot_rect);
        let pos = egui::pos2(x, plot_rect.top() + 8.0);
        painter.circle_stroke(pos, 3.0, egui::Stroke::new(1.4, WARN_TEXT_COLOR));
        hit_candidates.push((pos, poly_idx, row_idx));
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
        response.on_hover_text(format!(
            "{} ({})\nDate: {}\nMean: {} · Median: {}\nValid: {} px · Masked: {} px",
            row.polygon_name,
            row.polygon_id,
            row.date_label,
            fmt_opt_4(row.stats.mean),
            fmt_opt_4(row.stats.median),
            row.stats.valid_px,
            row.stats.qa_masked_px,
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
    let Some((outer, response, painter, plot_rect)) = allocate_chart_frame(
        ui,
        width,
        height,
        88.0,
        res.unit.is_some(),
        egui::Sense::click(),
    ) else {
        return ChartInteraction::default();
    };

    let mut min_v = f64::INFINITY;
    let mut max_v = f64::NEG_INFINITY;
    for row in &res.rows {
        if let Some(lo) = row.stats.min
            && lo.is_finite()
        {
            min_v = min_v.min(lo);
        }
        if let Some(hi) = row.stats.max
            && hi.is_finite()
        {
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
    if let Some(unit) = res.unit.as_deref() {
        painter.text(
            egui::pos2(plot_rect.left(), outer.top() + 1.0),
            egui::Align2::LEFT_TOP,
            unit,
            font.clone(),
            CHART_AXIS_TEXT,
        );
    }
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
        let align = match step {
            0 => egui::Align2::LEFT_TOP,
            3 => egui::Align2::RIGHT_TOP,
            _ => egui::Align2::CENTER_TOP,
        };
        painter.text(
            egui::pos2(x, plot_rect.bottom() + 3.0),
            align,
            fmt_axis_value(val),
            font.clone(),
            CHART_AXIS_TEXT,
        );
    }

    if res.rows.is_empty() {
        painter.text(
            plot_rect.center(),
            egui::Align2::CENTER_CENTER,
            "No zonal rows",
            font,
            CHART_AXIS_TEXT,
        );
        painter.rect_stroke(
            plot_rect,
            2.0,
            egui::Stroke::new(1.0, CHART_BORDER),
            egui::StrokeKind::Inside,
        );
        return ChartInteraction::default();
    }

    let max_fit_rows = ((plot_rect.height() / 16.0).floor() as usize).clamp(1, 12);
    let truncated = res.rows.len() > max_fit_rows;
    let visible_count = if truncated {
        (max_fit_rows - 1).max(1)
    } else {
        res.rows.len()
    };
    let hidden_count = res.rows.len().saturating_sub(visible_count);

    // Ensure a selected polygon beyond the visible cap still appears in the last
    // visible lane so linked table/globe selection stays visible in the chart.
    let mut display_indices: Vec<usize> = (0..visible_count).collect();
    if truncated
        && let Some(sel) = selected_polygon
        && let Some(sel_pos) = res.rows.iter().position(|r| r.polygon_index == sel)
        && sel_pos >= visible_count
        && let Some(last) = display_indices.last_mut()
    {
        *last = sel_pos;
    }

    let lanes_height = if truncated {
        (plot_rect.height() - 14.0).max(16.0)
    } else {
        plot_rect.height()
    };
    let row_h = lanes_height / (display_indices.len() as f32);
    let mut out_hovered = None;
    let mut out_clicked = None;
    let mut hover_tip: Option<String> = None;

    for (lane, &row_idx) in display_indices.iter().enumerate() {
        let row = &res.rows[row_idx];
        let y_top = plot_rect.top() + (lane as f32) * row_h;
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
            let mut tip = format!(
                "{} ({}) · {}\nMean: {} · Median: {}\nMin..Max: {} .. {}\nValid: {} px · Masked: {} px",
                row.polygon_name,
                row.polygon_id,
                row.status.label(),
                fmt_opt_4(row.stats.mean),
                fmt_opt_4(row.stats.median),
                fmt_opt_4(row.stats.min),
                fmt_opt_4(row.stats.max),
                row.stats.valid_px,
                row.stats.qa_masked_px,
            );
            if let Some(err) = &row.error {
                tip.push_str(&format!("\nError: {err}"));
            }
            hover_tip = Some(tip);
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

        let col = series_color(row.polygon_index);
        if row.status == EpochRowStatus::Ok
            && let (Some(lo), Some(hi), Some(q25), Some(med), Some(q75)) = (
                row.stats.min,
                row.stats.max,
                row.stats.p25,
                row.stats.median,
                row.stats.p75,
            )
            && lo.is_finite()
            && hi.is_finite()
            && q25.is_finite()
            && med.is_finite()
            && q75.is_finite()
        {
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
            // Mean dot with dark halo so it remains readable over warm IQR fills.
            if let Some(mean) = row.stats.mean
                && mean.is_finite()
            {
                let mpos = egui::pos2(val_to_x(mean), y_mid);
                painter.circle_filled(mpos, 3.8, CHART_BG);
                painter.circle_filled(mpos, 2.8, SELECTION_ACCENT_COLOR);
            }
        } else {
            let cue_col = match row.status {
                EpochRowStatus::QaMasked => WARN_TEXT_COLOR,
                EpochRowStatus::Failed => ERROR_TEXT_COLOR,
                _ => CHART_AXIS_TEXT,
            };
            painter.text(
                egui::pos2(plot_rect.center().x, y_mid),
                egui::Align2::CENTER_CENTER,
                row.status.label(),
                font.clone(),
                cue_col,
            );
        }
    }

    if hidden_count > 0 {
        painter.text(
            egui::pos2(plot_rect.right() - 4.0, plot_rect.bottom() - 2.0),
            egui::Align2::RIGHT_BOTTOM,
            format!("+{hidden_count} more in table"),
            font,
            CHART_AXIS_TEXT,
        );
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
