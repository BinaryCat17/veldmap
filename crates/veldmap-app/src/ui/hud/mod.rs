//! Baseline GIS HUD widgets: dynamic metric scale bar, North compass /
//! Reset-North control, scientific colorbar legend, basemap attribution badge,
//! globe coordinate context menu, and split-screen Swipe curtain & controls bar.

mod labels;
mod swipe;

use eframe::egui;

use crate::colormap::ColorbarInfo;
use crate::format::{self, compute_scale_bar};
use crate::ui::widgets::paint_colormap_ramp;

pub(crate) use labels::{paint_edit_handles, paint_vector_labels};
pub(crate) use swipe::{SwipeHudAction, SwipeHudMode, paint_swipe_curtain, show_swipe_controls};

pub(super) const HUD_PANEL_BG: egui::Color32 =
    egui::Color32::from_rgba_unmultiplied_const(11, 19, 32, 196);
pub(super) const HUD_PANEL_BG_HOVER: egui::Color32 =
    egui::Color32::from_rgba_unmultiplied_const(26, 40, 62, 224);
const HUD_ATTRIBUTION_BG: egui::Color32 =
    egui::Color32::from_rgba_unmultiplied_const(10, 16, 26, 175);
const HUD_BORDER_SUBTLE: egui::Color32 =
    egui::Color32::from_rgba_unmultiplied_const(168, 185, 155, 110);
pub(super) const HUD_BORDER_STRONG: egui::Color32 =
    egui::Color32::from_rgba_unmultiplied_const(168, 185, 155, 140);
pub(super) const HUD_INK_PRIMARY: egui::Color32 = egui::Color32::from_rgb(245, 242, 232);
const HUD_ATTRIBUTION_TEXT: egui::Color32 =
    egui::Color32::from_rgba_unmultiplied_const(235, 240, 246, 235);
const COMPASS_NEEDLE_NORTH: egui::Color32 = egui::Color32::from_rgb(220, 78, 66);
const COMPASS_NEEDLE_SOUTH: egui::Color32 = egui::Color32::from_rgb(210, 215, 220);

const SCALE_BAR_MARGIN_PT: f32 = 16.0;
const SCALE_BAR_PAD_X_PT: f32 = 10.0;
const SCALE_BAR_GAP_PT: f32 = 16.0;
const SCALE_BAR_MIN_WIDTH_PT: f32 = 48.0;
const SCALE_BAR_MAX_WIDTH_PT: f32 = 160.0;

fn scale_bar_max_width(available_width: f32) -> f32 {
    (available_width * 0.35).clamp(SCALE_BAR_MIN_WIDTH_PT, SCALE_BAR_MAX_WIDTH_PT)
}

pub(super) fn paint_hud_card(painter: &egui::Painter, rect: egui::Rect) {
    painter.rect_filled(rect, 6.0, HUD_PANEL_BG);
    painter.rect_stroke(
        rect,
        6.0,
        egui::Stroke::new(1.0, HUD_BORDER_SUBTLE),
        egui::StrokeKind::Inside,
    );
}

/// Horizontal screen width in logical points reserved on the bottom-left for
/// the metric scale bar plus spacing, so right-aligned viewport overlays (e.g.
/// the basemap attribution pill) never collide with it.
fn scale_bar_reserved_width(viewport_width_pt: f32) -> f32 {
    let max_bar_w = scale_bar_max_width(viewport_width_pt);
    SCALE_BAR_MARGIN_PT + max_bar_w + SCALE_BAR_PAD_X_PT * 2.0 + SCALE_BAR_GAP_PT
}

/// Remaining horizontal width in logical points available to right-aligned
/// bottom-edge viewport overlays (e.g. attribution pill) without colliding
/// with the bottom-left scale bar.
fn available_right_overlay_width(viewport_width_pt: f32, pad_x: f32, margin: f32) -> f32 {
    viewport_width_pt - scale_bar_reserved_width(viewport_width_pt) - (pad_x * 2.0 + margin)
}

/// Paint a crisp floating dynamic metric scale bar in the bottom-left corner
/// of `viewport_rect`, returning its painted bounding rectangle if visible.
pub(crate) fn paint_scale_bar(
    painter: &egui::Painter,
    viewport_rect: egui::Rect,
    m_per_pt: f64,
) -> Option<egui::Rect> {
    if !m_per_pt.is_finite()
        || m_per_pt <= 0.0
        || viewport_rect.width() < 120.0
        || viewport_rect.height() < 80.0
    {
        return None;
    }
    let max_width_pt = scale_bar_max_width(viewport_rect.width());
    // Hide the tangent-plane scale bar at extreme orbital zoom where the bar
    // would exceed 10,000 km and no longer reflects curved planetary scale.
    if m_per_pt * f64::from(max_width_pt) > 10_000_000.0 {
        return None;
    }
    let (label, bar_w) = compute_scale_bar(m_per_pt, max_width_pt);
    let margin = SCALE_BAR_MARGIN_PT;
    let pad_x = SCALE_BAR_PAD_X_PT;
    let pad_y = 6.0;
    let box_w = bar_w + pad_x * 2.0;
    let box_h = 34.0;

    let box_rect = egui::Rect::from_min_size(
        egui::pos2(
            viewport_rect.left() + margin,
            viewport_rect.bottom() - margin - box_h,
        ),
        egui::vec2(box_w, box_h),
    );

    paint_hud_card(painter, box_rect);

    let y_bar = box_rect.bottom() - pad_y - 3.0;
    let x0 = box_rect.left() + pad_x;
    let x1 = x0 + bar_w;
    let stroke = egui::Stroke::new(2.0, HUD_INK_PRIMARY);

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
        HUD_INK_PRIMARY,
    );
    Some(box_rect)
}

/// Interactive floating North compass dial in the top-right corner of
/// `viewport_rect`. Hosted in a `Background`-ordered `egui::Area` so it sits
/// cleanly above the `CentralPanel` globe (capturing clicks/hovers) while
/// staying strictly beneath floating `Order::Middle` windows.
pub(crate) fn show_north_compass(
    ctx: &egui::Context,
    viewport_rect: egui::Rect,
    heading_deg: f64,
) -> (bool, egui::Rect) {
    let size = 48.0;
    let margin = 16.0;
    let pos = egui::pos2(
        viewport_rect.right() - margin - size,
        viewport_rect.top() + margin,
    );

    let area_resp = egui::Area::new(egui::Id::unique("north_compass_overlay"))
        .order(egui::Order::Background)
        .fixed_pos(pos)
        .interactable(true)
        .show(ctx, |ui| {
            let (compass_rect, response) =
                ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::click());
            let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
            let painter = ui.painter();
            let center = compass_rect.center();
            let radius = size * 0.5;
            let bg = if response.hovered() {
                HUD_PANEL_BG_HOVER
            } else {
                HUD_PANEL_BG
            };
            painter.circle_filled(center, radius, bg);
            painter.circle_stroke(center, radius, egui::Stroke::new(1.0, HUD_BORDER_STRONG));

            // Needle points toward geographic North (rotated counter-clockwise by heading).
            let angle = -(heading_deg as f32).to_radians();
            let (sin_a, cos_a) = angle.sin_cos();
            let rot = |dx: f32, dy: f32| {
                egui::pos2(
                    center.x + dx * cos_a - dy * sin_a,
                    center.y + dx * sin_a + dy * cos_a,
                )
            };

            let tip_n = rot(0.0, -radius * 0.48);
            let tip_s = rot(0.0, radius * 0.52);
            let left = rot(-4.0, 0.0);
            let right = rot(4.0, 0.0);

            painter.add(egui::Shape::convex_polygon(
                vec![tip_n, right, left],
                COMPASS_NEEDLE_NORTH,
                egui::Stroke::NONE,
            ));
            painter.add(egui::Shape::convex_polygon(
                vec![tip_s, left, right],
                COMPASS_NEEDLE_SOUTH,
                egui::Stroke::NONE,
            ));
            painter.text(
                rot(0.0, -radius * 0.72),
                egui::Align2::CENTER_CENTER,
                "N",
                egui::FontId::proportional(9.5),
                egui::Color32::WHITE,
            );

            let clicked = response.clicked();
            response.on_hover_text(format!(
                "Heading: {heading_deg:.1}°\nClick or press N to reset North"
            ));
            (clicked, compass_rect)
        });

    area_resp.inner
}

/// Paint a compact, high-contrast attribution pill in the bottom-right corner
/// of the globe viewport so NASA GIBS and EOX CC BY-NC-SA 4.0 credits remain visible
/// without overlapping the bottom-left metric scale bar at narrow widths.
/// Returns its painted bounding rectangle if visible.
pub(crate) fn paint_attribution_badge(
    painter: &egui::Painter,
    rect: egui::Rect,
    attribution: &str,
) -> Option<egui::Rect> {
    if attribution.is_empty() || rect.height() < 60.0 {
        return None;
    }

    let pad_x = 8.0;
    let pad_y = 4.0;
    let margin = 10.0;
    let avail = available_right_overlay_width(rect.width(), pad_x, margin);
    if avail < 100.0 {
        return None;
    }

    let font = egui::FontId::proportional(11.0);
    let max_width = avail.min(560.0);
    let galley = painter.layout(
        attribution.to_owned(),
        font,
        HUD_ATTRIBUTION_TEXT,
        max_width,
    );

    let size = galley.size() + egui::vec2(pad_x * 2.0, pad_y * 2.0);
    let badge_rect = egui::Rect::from_min_size(
        egui::pos2(
            rect.right() - margin - size.x,
            rect.bottom() - margin - size.y,
        ),
        size,
    );

    painter.rect_filled(badge_rect, 4.0, HUD_ATTRIBUTION_BG);
    painter.galley(
        badge_rect.min + egui::vec2(pad_x, pad_y),
        galley,
        egui::Color32::WHITE,
    );
    Some(badge_rect)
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

/// Paint a floating horizontal colorbar HUD above the bottom-left scale bar
/// (or anchored directly to the bottom-left margin when the scale bar is hidden
/// at extreme orbital zoom) whenever the topmost active overlay is on a
/// scientific (`R32Float`) track.
pub(crate) fn paint_colorbar(
    painter: &egui::Painter,
    viewport_rect: egui::Rect,
    scale_rect: Option<egui::Rect>,
    info: &ColorbarInfo,
) -> Option<egui::Rect> {
    if viewport_rect.width() < 260.0 || viewport_rect.height() < 150.0 {
        return None;
    }
    let box_w = (viewport_rect.width() * 0.28).clamp(180.0, 260.0);
    let box_h = 54.0;
    let margin_x = SCALE_BAR_MARGIN_PT;
    let bottom_y = scale_rect.map_or(viewport_rect.bottom() - SCALE_BAR_MARGIN_PT, |sr| {
        sr.top() - 8.0
    });
    let box_rect = egui::Rect::from_min_size(
        egui::pos2(viewport_rect.left() + margin_x, bottom_y - box_h),
        egui::vec2(box_w, box_h),
    );

    paint_hud_card(painter, box_rect);

    let pad_x = 8.0;
    let header_font = egui::FontId::proportional(10.5);
    let max_header_w = (box_w - pad_x * 2.0).max(24.0);
    let formatted_header = format_colorbar_header(info);
    let header = truncate_header_to_width(&formatted_header, max_header_w, |candidate| {
        painter
            .layout_no_wrap(candidate.to_owned(), header_font.clone(), HUD_INK_PRIMARY)
            .size()
            .x
    });
    let galley = painter.layout_no_wrap(header, header_font, HUD_INK_PRIMARY);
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
        egui::Stroke::new(0.8, HUD_BORDER_SUBTLE),
        egui::StrokeKind::Inside,
    );

    let mid = 0.5 * (info.min + info.max);
    let tick_y = bar_rect.bottom() + 9.0;
    let tick_font = egui::FontId::monospace(10.0);
    painter.text(
        egui::pos2(bar_rect.left(), tick_y),
        egui::Align2::LEFT_CENTER,
        format::format_scalar(info.min),
        tick_font.clone(),
        HUD_INK_PRIMARY,
    );
    painter.text(
        egui::pos2(bar_rect.center().x, tick_y),
        egui::Align2::CENTER_CENTER,
        format::format_scalar(mid),
        tick_font.clone(),
        HUD_INK_PRIMARY,
    );
    painter.text(
        egui::pos2(bar_rect.right(), tick_y),
        egui::Align2::RIGHT_CENTER,
        format::format_scalar(info.max),
        tick_font,
        HUD_INK_PRIMARY,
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

    use super::{format_colorbar_header, paint_colorbar, truncate_header_to_width};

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

        // Tight boundary just after `NDVI · ` trims the dangling separator before `…`.
        let tight = truncate_header_to_width("NDVI · Source", 42.0, measure);
        assert_eq!(tight, "NDVI…");

        // Headless narrow paint_colorbar keeps `NDVI` fully intact and truncates long source with `…`.
        let mut harness = HeadlessUiHarness::new(VIEWPORT_NARROW);
        let info = sample_colorbar(
            "Extremely Long Sentinel-2 L2A Surface Reflectance Product Archive · NDVI",
            None,
            false,
        );
        let vp_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(640.0, 480.0));
        let frame = harness.run_frame(Vec::new(), |ui| {
            egui::CentralPanel::default()
                .show(ui, |ui| paint_colorbar(ui.painter(), vp_rect, None, &info))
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
}
