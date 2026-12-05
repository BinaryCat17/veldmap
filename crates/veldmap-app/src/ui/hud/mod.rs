//! Inset-aware GIS HUD widgets: dynamic metric scale bar, scientific colorbar
//! legend, top-left analytical provenance pill, globe coordinate context menu,
//! vector labels, edit handles, and split-screen Swipe curtain.

mod labels;
pub(crate) mod provenance;
pub(crate) mod swipe;

use eframe::egui;

use crate::colormap::ColorbarInfo;
use crate::format::{self, compute_scale_bar};
use crate::ui::theme;
use crate::ui::widgets::paint_colormap_ramp;

pub(crate) use labels::{paint_edit_handles, paint_measure_overlay, paint_vector_labels};
pub(crate) use provenance::{ProvenancePillAction, show_provenance_pill};
pub(crate) use swipe::{
    CompareBarMode, CompareDatesChoice, CompareDatesMode, SwipeHudAction, SwipeHudMode,
    paint_swipe_curtain,
};

const SCALE_BAR_MARGIN_X_PT: f32 = 10.0;
const SCALE_BAR_MARGIN_BOTTOM_PT: f32 = 10.0;
const SCALE_BAR_PAD_X_PT: f32 = 10.0;
const SCALE_BAR_MIN_WIDTH_PT: f32 = 48.0;
const SCALE_BAR_MAX_WIDTH_PT: f32 = 160.0;
const COLORBAR_MIN_WIDTH_PT: f32 = 176.0;
const COLORBAR_MAX_WIDTH_PT: f32 = 250.0;

fn scale_bar_max_width(available_width: f32) -> f32 {
    (available_width * 0.32).clamp(SCALE_BAR_MIN_WIDTH_PT, SCALE_BAR_MAX_WIDTH_PT)
}

fn colorbar_box_width(available_width: f32) -> f32 {
    (available_width * 0.28).clamp(COLORBAR_MIN_WIDTH_PT, COLORBAR_MAX_WIDTH_PT)
}

pub(super) fn paint_hud_card(painter: &egui::Painter, rect: egui::Rect) {
    theme::paint_glass_card(painter, rect, 6.0);
}

/// Compute the bottom Y baseline for bottom-left HUD cards (Scale Bar and
/// Colorbar) so that whenever they would horizontally encroach within `12 pt`
/// of a visible floating bottom-center `timeline_rect`, both stack cleanly
/// above `timeline_rect.top() - 8.0`.
pub(crate) fn resolve_bottom_left_hud_baseline(
    viewport_rect: egui::Rect,
    safe_rect: egui::Rect,
    timeline_rect: Option<egui::Rect>,
    max_card_width: f32,
) -> f32 {
    let default_bottom = viewport_rect.bottom() - SCALE_BAR_MARGIN_BOTTOM_PT;
    if let Some(tl) = timeline_rect {
        let left_x = safe_rect.left() + SCALE_BAR_MARGIN_X_PT;
        if left_x + max_card_width + 12.0 > tl.left() {
            return (tl.top() - 8.0).min(default_bottom);
        }
    }
    default_bottom
}

/// Paint the bottom-left dynamic metric scale bar and optional scientific
/// colorbar stacked cleanly above it, automatically lifting above
/// `timeline_rect.top() - 8` whenever the floating Timeline horizontally
/// encroaches. Returns `(scale_rect, colorbar_rect)`.
pub(crate) fn paint_bottom_left_huds(
    painter: &egui::Painter,
    viewport_rect: egui::Rect,
    safe_rect: egui::Rect,
    timeline_rect: Option<egui::Rect>,
    m_per_pt: f64,
    colorbar: Option<&ColorbarInfo>,
) -> (Option<egui::Rect>, Option<egui::Rect>) {
    let scale_candidate = compute_scale_bar_dims(safe_rect, m_per_pt);
    let cb_width = colorbar
        .filter(|_| safe_rect.width() >= 210.0 && safe_rect.height() >= 120.0)
        .map(|_| colorbar_box_width(safe_rect.width()).min((safe_rect.width() - 20.0).max(160.0)));

    let max_card_w = scale_candidate
        .as_ref()
        .map_or(0.0_f32, |(_, _, box_w)| *box_w)
        .max(cb_width.unwrap_or(0.0));

    let bottom_y =
        resolve_bottom_left_hud_baseline(viewport_rect, safe_rect, timeline_rect, max_card_w);

    let scale_rect = scale_candidate.map(|(label, bar_w, box_w)| {
        paint_scale_bar_at(
            painter,
            safe_rect.left() + SCALE_BAR_MARGIN_X_PT,
            bottom_y,
            &label,
            bar_w,
            box_w,
        )
    });

    let colorbar_rect = if let (Some(info), Some(box_w)) = (colorbar, cb_width) {
        let cb_bottom = scale_rect.map_or(bottom_y, |sr| sr.top() - 8.0);
        paint_colorbar_at(
            painter,
            safe_rect.left() + SCALE_BAR_MARGIN_X_PT,
            cb_bottom,
            box_w,
            info,
        )
    } else {
        None
    };

    (scale_rect, colorbar_rect)
}

fn compute_scale_bar_dims(safe_rect: egui::Rect, m_per_pt: f64) -> Option<(String, f32, f32)> {
    if !m_per_pt.is_finite()
        || m_per_pt <= 0.0
        || safe_rect.width() < 120.0
        || safe_rect.height() < 80.0
    {
        return None;
    }
    let max_width_pt = scale_bar_max_width(safe_rect.width());
    // Hide the tangent-plane scale bar at extreme orbital zoom where the bar
    // would exceed 10,000 km and no longer reflects curved planetary scale.
    if m_per_pt * f64::from(max_width_pt) > 10_000_000.0 {
        return None;
    }
    let (label, bar_w) = compute_scale_bar(m_per_pt, max_width_pt);
    let box_w = bar_w + SCALE_BAR_PAD_X_PT * 2.0;
    Some((label, bar_w, box_w))
}

fn paint_scale_bar_at(
    painter: &egui::Painter,
    left_x: f32,
    bottom_y: f32,
    label: &str,
    bar_w: f32,
    box_w: f32,
) -> egui::Rect {
    let pad_x = SCALE_BAR_PAD_X_PT;
    let pad_y = 6.0;
    let box_h = 34.0;

    let box_rect = egui::Rect::from_min_size(
        egui::pos2(left_x, bottom_y - box_h),
        egui::vec2(box_w, box_h),
    );

    paint_hud_card(painter, box_rect);

    let y_bar = box_rect.bottom() - pad_y - 3.0;
    let x0 = box_rect.left() + pad_x;
    let x1 = x0 + bar_w;
    let stroke = egui::Stroke::new(2.0, theme::TEXT_PRIMARY);

    painter.line_segment([egui::pos2(x0, y_bar), egui::pos2(x1, y_bar)], stroke);
    painter.line_segment(
        [egui::pos2(x0, y_bar - 5.0), egui::pos2(x0, y_bar + 1.0)],
        stroke,
    );
    painter.line_segment(
        [egui::pos2(x1, y_bar - 5.0), egui::pos2(x1, y_bar + 1.0)],
        stroke,
    );

    painter.text(
        egui::pos2(x0 + bar_w * 0.5, box_rect.top() + 11.0),
        egui::Align2::CENTER_CENTER,
        label,
        egui::FontId::monospace(12.0),
        theme::TEXT_PRIMARY,
    );
    box_rect
}

fn clean_colorbar_source_name(src: &str) -> &str {
    let trimmed = src.trim();
    trimmed
        .strip_suffix(" Live Mosaic")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(trimmed)
}

fn with_colorbar_unit(label: &str, unit: Option<&str>) -> String {
    match unit {
        Some(u) => format!("{label} [{u}]"),
        None => label.to_owned(),
    }
}

fn source_already_starts_with_metric(src: &str, metric: &str) -> bool {
    let src_len = src.len();
    let metric_len = metric.len();
    if metric_len == 0 || src_len < metric_len {
        return false;
    }
    if !src.is_char_boundary(metric_len) || !src[..metric_len].eq_ignore_ascii_case(metric) {
        return false;
    }
    src[metric_len..]
        .chars()
        .next()
        .is_none_or(|c| c.is_whitespace() || matches!(c, '(' | '[' | '·' | ':' | '-'))
}

/// Format a colorbar header metric-first (e.g. `"NDVI · Sentinel-2 L2A"` or
/// `"Slope [°] · COP-DEM GLO-30"`) so narrow HUD cards keep the scientific
/// index/metric visible at the leading edge instead of clipping it at the right.
pub(crate) fn format_colorbar_header(info: &ColorbarInfo) -> String {
    let unit = if info.log10_db {
        Some("dB")
    } else {
        info.units
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
    };
    let title = info.title.trim();
    if let Some((raw_src, raw_metric)) = title.rsplit_once(" · ") {
        let src = clean_colorbar_source_name(raw_src);
        let metric = raw_metric.trim();
        if !src.is_empty() && !metric.is_empty() {
            if source_already_starts_with_metric(src, metric) {
                return with_colorbar_unit(src, unit);
            }
            return format!("{} · {src}", with_colorbar_unit(metric, unit));
        }
    }
    if let Some(rest) = title.strip_prefix("Δ ")
        && let Some(without_close) = rest.strip_suffix(')')
        && let Some((raw_src, raw_metric)) = without_close.rsplit_once(" (")
    {
        let src = clean_colorbar_source_name(raw_src);
        let metric = raw_metric.trim();
        if !src.is_empty() && !metric.is_empty() && !metric.contains('−') && !metric.contains(" - ")
        {
            return format!("Δ {} · {src}", with_colorbar_unit(metric, unit));
        }
    }
    with_colorbar_unit(title, unit)
}

/// Truncate `header` with a single-character ellipsis (`…`) so its measured
/// width fits within `max_width`, trimming dangling separators before `…`.
pub(crate) fn truncate_header_to_width(
    header: &str,
    max_width: f32,
    measure: impl Fn(&str) -> f32,
) -> String {
    if !max_width.is_finite() || max_width <= 0.0 {
        return "…".to_owned();
    }
    if measure(header) <= max_width {
        return header.to_owned();
    }
    let char_ends: Vec<usize> = header
        .char_indices()
        .map(|(idx, ch)| idx + ch.len_utf8())
        .collect();
    let format_prefix = |count: usize| -> String {
        let raw = &header[..char_ends[count - 1]];
        let trimmed =
            raw.trim_end_matches(|c: char| c.is_whitespace() || matches!(c, '·' | '-' | '—'));
        if trimmed.is_empty() {
            "…".to_owned()
        } else {
            format!("{trimmed}…")
        }
    };
    let mut lo = 1usize;
    let mut hi = char_ends.len();
    let mut best: Option<String> = None;
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        let candidate = format_prefix(mid);
        if measure(&candidate) <= max_width {
            best = Some(candidate);
            lo = mid + 1;
        } else if mid == 1 {
            break;
        } else {
            hi = mid - 1;
        }
    }
    best.unwrap_or_else(|| "…".to_owned())
}

fn paint_colorbar_at(
    painter: &egui::Painter,
    left_x: f32,
    bottom_y: f32,
    box_w: f32,
    info: &ColorbarInfo,
) -> Option<egui::Rect> {
    let box_h = 54.0;
    let box_rect = egui::Rect::from_min_size(
        egui::pos2(left_x, bottom_y - box_h),
        egui::vec2(box_w, box_h),
    );

    paint_hud_card(painter, box_rect);

    let pad_x = 8.0;
    let header_font = egui::FontId::proportional(10.5);
    let max_header_w = (box_w - pad_x * 2.0).max(24.0);
    let formatted_header = format_colorbar_header(info);
    let header = truncate_header_to_width(&formatted_header, max_header_w, |candidate| {
        painter
            .layout_no_wrap(
                candidate.to_owned(),
                header_font.clone(),
                theme::TEXT_PRIMARY,
            )
            .size()
            .x
    });
    let galley = painter.layout_no_wrap(header, header_font, theme::TEXT_PRIMARY);
    painter.with_clip_rect(box_rect.shrink(4.0)).galley(
        egui::pos2(box_rect.left() + pad_x, box_rect.top() + 5.0),
        galley,
        egui::Color32::WHITE,
    );

    let bar_rect = egui::Rect::from_min_size(
        egui::pos2(box_rect.left() + pad_x, box_rect.top() + 22.0),
        egui::vec2(box_w - pad_x * 2.0, 12.0),
    );
    paint_colormap_ramp(painter, bar_rect, info.colormap, info.invert_colormap, 64);
    painter.rect_stroke(
        bar_rect,
        1.0,
        egui::Stroke::new(0.8, theme::HAIRLINE_BORDER_STRONG),
        egui::StrokeKind::Inside,
    );

    let mid = 0.5 * (info.min + info.max);
    let tick_y = bar_rect.bottom() + 9.0;
    let tick_font = egui::FontId::monospace(10.0);
    let tick_units = (!info.log10_db).then_some(info.units.as_deref()).flatten();
    painter.text(
        egui::pos2(bar_rect.left(), tick_y),
        egui::Align2::LEFT_CENTER,
        format::format_colorbar_tick(info.min, tick_units),
        tick_font.clone(),
        theme::TEXT_PRIMARY,
    );
    painter.text(
        egui::pos2(bar_rect.center().x, tick_y),
        egui::Align2::CENTER_CENTER,
        format::format_colorbar_tick(mid, tick_units),
        tick_font.clone(),
        theme::TEXT_PRIMARY,
    );
    painter.text(
        egui::pos2(bar_rect.right(), tick_y),
        egui::Align2::RIGHT_CENTER,
        format::format_colorbar_tick(info.max, tick_units),
        tick_font,
        theme::TEXT_PRIMARY,
    );

    Some(box_rect)
}

/// Globe secondary-click context menu allowing the user to copy cursor or
/// camera-center coordinates as signed DD, DMS, or MGRS.
fn show_coord_copy_section(
    ui: &mut egui::Ui,
    heading: &str,
    (lat, lon): (f64, f64),
    buttons: [(&str, &'static str); 3],
    copied_choice: &mut Option<(&'static str, String)>,
) {
    ui.label(egui::RichText::new(heading).strong().small());
    let formatters: [fn(f64, f64) -> String; 3] = [
        format::format_signed_dd,
        format::format_dms,
        format::format_mgrs_copy,
    ];
    for ((btn_label, copy_label), fmt_fn) in buttons.into_iter().zip(formatters) {
        if ui.button(btn_label).clicked() {
            *copied_choice = Some((copy_label, fmt_fn(lat, lon)));
            ui.close();
        }
    }
}

pub(crate) fn show_coord_context_menu(
    response: &egui::Response,
    open_command: Option<egui::SetOpenCommand>,
    cursor_geo: Option<(f64, f64)>,
    center_geo: (f64, f64),
) -> Option<(&'static str, String)> {
    let mut copied_choice: Option<(&'static str, String)> = None;
    egui::Popup::menu(response)
        .id(response.id.with("globe_coord_context_menu"))
        .at_pointer_fixed()
        .open_memory(open_command)
        .show(|ui| {
            if let Some(pt) = cursor_geo {
                show_coord_copy_section(
                    ui,
                    "Copy Cursor Coordinates",
                    pt,
                    [
                        ("Decimal Degrees (DD)", "Cursor DD"),
                        ("Degrees Minutes Seconds (DMS)", "Cursor DMS"),
                        ("MGRS", "Cursor MGRS"),
                    ],
                    &mut copied_choice,
                );
                ui.separator();
            }
            show_coord_copy_section(
                ui,
                "Copy Center Coordinates",
                center_geo,
                [
                    ("Center DD", "Center DD"),
                    ("Center DMS", "Center DMS"),
                    ("Center MGRS", "Center MGRS"),
                ],
                &mut copied_choice,
            );
        });
    copied_choice
}

#[cfg(test)]
mod colorbar_header_tests {
    use eframe::egui;

    use crate::colormap::{ColorbarInfo, ColormapId};
    use crate::ui::test_harness::{HeadlessUiHarness, VIEWPORT_NARROW, output_contains_text};

    use super::{
        format_colorbar_header, paint_bottom_left_huds, resolve_bottom_left_hud_baseline,
        truncate_header_to_width,
    };

    fn sample_colorbar(title: &str, units: Option<&str>, log10_db: bool) -> ColorbarInfo {
        ColorbarInfo {
            title: title.to_owned(),
            units: units.map(str::to_owned),
            min: -0.2,
            max: 0.9,
            log10_db,
            colormap: ColormapId::RdYlGn,
            invert_colormap: false,
        }
    }

    #[test]
    fn colorbar_header_formats_metric_first_and_preserves_units() {
        assert_eq!(
            format_colorbar_header(&sample_colorbar(
                "Sentinel-2 L2A Live Mosaic · NDVI",
                None,
                false
            )),
            "NDVI · Sentinel-2 L2A"
        );
        assert_eq!(
            format_colorbar_header(&sample_colorbar("COP-DEM GLO-30 · Slope", Some("°"), false)),
            "Slope [°] · COP-DEM GLO-30"
        );
        assert_eq!(
            format_colorbar_header(&sample_colorbar(
                "Δ Sentinel-2 L2A Live Mosaic (NBR)",
                None,
                false
            )),
            "Δ NBR · Sentinel-2 L2A"
        );
        assert_eq!(
            format_colorbar_header(&sample_colorbar("NDVI (B8, B4) · NDVI", None, false)),
            "NDVI (B8, B4)"
        );
        assert_eq!(
            format_colorbar_header(&sample_colorbar("sentinel1_vv.tif", None, true)),
            "sentinel1_vv.tif [dB]"
        );
    }

    #[test]
    fn colorbar_header_truncates_with_ellipsis_without_clipping_index_name() {
        let header = "NDVI · Very Long Multi-Spectral Orthophoto Mosaic Dataset 2024";
        let measure = |s: &str| s.chars().count() as f32 * 6.0;
        let fitted = truncate_header_to_width(header, 120.0, measure);
        assert!(
            measure(&fitted) <= 120.0,
            "fitted '{fitted}' exceeded width"
        );
        assert!(
            fitted.starts_with("NDVI · "),
            "metric prefix must remain intact, got '{fitted}'"
        );
        assert!(
            fitted.ends_with('…'),
            "truncated header must end with ellipsis, got '{fitted}'"
        );

        let tight = truncate_header_to_width("NDVI · Source", 42.0, measure);
        assert_eq!(tight, "NDVI…");

        let mut harness = HeadlessUiHarness::new(VIEWPORT_NARROW);
        let info = sample_colorbar(
            "Extremely Long Sentinel-2 L2A Surface Reflectance Product Archive · NDVI",
            None,
            false,
        );
        let vp_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(640.0, 480.0));
        let frame = harness.run_frame(Vec::new(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                paint_bottom_left_huds(ui.painter(), vp_rect, vp_rect, None, 10.0, Some(&info))
            })
        });
        assert!(
            output_contains_text(&frame.output.shapes, "NDVI · "),
            "painted colorbar header must lead with full 'NDVI · ' metric"
        );
        assert!(
            output_contains_text(&frame.output.shapes, "…"),
            "long colorbar header must truncate with ellipsis inside narrow box_w"
        );
    }

    #[test]
    fn bottom_left_huds_lift_cleanly_above_encroaching_timeline() {
        let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024.0, 676.0));
        let safe = egui::Rect::from_min_max(egui::pos2(294.0, 54.0), egui::pos2(966.0, 676.0));
        // Centered 520 pt timeline inside safe_rect -> left = 630 - 260 = 370.
        // Scale/colorbar left = 294 + 10 = 304, width = 188 -> right = 492 > 370!
        let timeline = egui::Rect::from_min_max(egui::pos2(370.0, 606.0), egui::pos2(890.0, 666.0));
        let baseline = resolve_bottom_left_hud_baseline(vp, safe, Some(timeline), 188.0);
        assert!(
            baseline <= timeline.top() - 8.0,
            "encroaching timeline must lift scale bar + colorbar above timeline.top() - 8, got {baseline}"
        );

        // Wide screen where timeline sits well to the right of bottom-left cards.
        let wide_vp = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1600.0, 876.0));
        let wide_safe =
            egui::Rect::from_min_max(egui::pos2(294.0, 54.0), egui::pos2(1542.0, 876.0));
        let wide_tl = egui::Rect::from_min_max(egui::pos2(608.0, 806.0), egui::pos2(1228.0, 866.0));
        let wide_baseline =
            resolve_bottom_left_hud_baseline(wide_vp, wide_safe, Some(wide_tl), 220.0);
        assert!(
            (wide_baseline - (wide_vp.bottom() - 10.0)).abs() < 1e-3,
            "non-encroaching timeline must keep scale bar anchored at bottom-left, got {wide_baseline}"
        );
    }
}
