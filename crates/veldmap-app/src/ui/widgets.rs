//! Reusable `egui` widgets and interaction helpers shared across HUD and side
//! panels (colormap ramps, color swatches, Web Mercator area warning, loading
//! shimmer, drag-commit tracking, and opacity sliders).

use std::fmt::Debug;
use std::hash::Hash;
use std::time::Duration;

use eframe::egui;

use crate::colormap::{ColormapId, sample_colormap_srgb};

use super::icons::{IconKind, paint_icon};
use super::theme;

/// Reusable translucent dark-glass frame for floating workstation cards & pills.
pub(crate) fn floating_card_frame() -> egui::Frame {
    egui::Frame::NONE
        .fill(theme::GLASS_PANEL_BG)
        .stroke(egui::Stroke::new(1.0, theme::HAIRLINE_BORDER))
        .corner_radius(theme::RADIUS_CARD)
        .inner_margin(egui::Margin::same(10))
}

/// Compact floating dark-glass pill frame (tighter padding for bars & mode pills).
pub(crate) fn floating_pill_frame() -> egui::Frame {
    egui::Frame::NONE
        .fill(theme::GLASS_PANEL_BG)
        .stroke(egui::Stroke::new(1.0, theme::HAIRLINE_BORDER))
        .corner_radius(theme::RADIUS_CARD)
        .inner_margin(egui::Margin::symmetric(10, 5))
}

/// Nested elevated card frame for list rows and sub-panels inside floating cards.
pub(crate) fn elevated_card_frame() -> egui::Frame {
    egui::Frame::NONE
        .fill(theme::ELEVATED_CARD_BG)
        .stroke(egui::Stroke::new(1.0, theme::HAIRLINE_BORDER))
        .corner_radius(6.0)
        .inner_margin(egui::Margin::same(8))
}

/// Compact horizontal segmented control returning `Some(new_value)` on click.
pub(crate) fn segmented_control<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    current: T,
    options: &[(T, &str)],
) -> Option<T> {
    segmented_control_iter(ui, current, options.iter().map(|&(v, l)| (v, l, None)))
}

/// Compact horizontal segmented control with optional per-segment hover
/// tooltips, returning `Some(new_value)` on click.
pub(crate) fn segmented_control_with_tooltips<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    current: T,
    options: &[(T, &str, Option<&str>)],
) -> Option<T> {
    segmented_control_iter(ui, current, options.iter().copied())
}

fn segmented_control_iter<'a, T: Copy + PartialEq + 'a>(
    ui: &mut egui::Ui,
    current: T,
    options: impl IntoIterator<Item = (T, &'a str, Option<&'a str>)>,
) -> Option<T> {
    let mut picked = None;
    egui::Frame::NONE
        .fill(theme::INPUT_WELL_BG)
        .stroke(egui::Stroke::new(1.0, theme::HAIRLINE_BORDER))
        .corner_radius(theme::RADIUS_CONTROL)
        .inner_margin(egui::Margin::same(2))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                ui.spacing_mut().button_padding.x = 4.5;
                for (value, label, tooltip) in options {
                    let active = value == current;
                    let fill = if active {
                        theme::ACCENT_FILL_SUBTLE
                    } else {
                        egui::Color32::TRANSPARENT
                    };
                    // Keep an identical 1 pt stroke width on inactive tabs
                    // (transparent) so switching active segments never shifts
                    // neighboring button rects by 2 pt.
                    let stroke = if active {
                        egui::Stroke::new(1.0, theme::ACTIVE_BORDER)
                    } else {
                        egui::Stroke::new(1.0, egui::Color32::TRANSPARENT)
                    };
                    let text_color = if active {
                        theme::TEXT_PRIMARY
                    } else {
                        theme::TEXT_MUTED
                    };
                    let btn =
                        egui::Button::new(egui::RichText::new(label).small().color(text_color))
                            .fill(fill)
                            .stroke(stroke)
                            .corner_radius(4.0);
                    let mut resp = ui.add(btn);
                    if let Some(tip) = tooltip {
                        resp = resp.on_hover_text(tip);
                    }
                    if resp.clicked() && !active {
                        picked = Some(value);
                    }
                }
            });
        });
    picked
}

/// High-emphasis accented CTA button (`#2B7FFF` / hover `#3D8BFF`),
/// automatically falling back to muted dark-glass slate when `!ui.is_enabled()`
/// so disabled CTAs never look like active blue buttons.
pub(crate) fn primary_button(ui: &mut egui::Ui, label: &str) -> egui::Response {
    let (fill, stroke, text_color) = if ui.is_enabled() {
        (
            theme::ACCENT_PRIMARY,
            egui::Stroke::new(1.0, theme::ACCENT_HOVER),
            egui::Color32::WHITE,
        )
    } else {
        (
            theme::ELEVATED_CARD_BG,
            egui::Stroke::new(1.0, theme::HAIRLINE_BORDER_STRONG),
            theme::TEXT_MUTED,
        )
    };
    let btn = egui::Button::new(egui::RichText::new(label).strong().color(text_color))
        .fill(fill)
        .stroke(stroke)
        .corner_radius(theme::RADIUS_CONTROL);
    ui.add(btn)
}

/// Uniform compact button (`RichText::small()` + `Button::small()`) so action
/// rows, Mode Pills, and dialog chip strips share identical font size and
/// vertical alignment alongside `menu_button` and `segmented_control`.
pub(crate) fn compact_button(ui: &mut egui::Ui, label: impl Into<String>) -> egui::Response {
    ui.add(egui::Button::new(egui::RichText::new(label).small()).small())
}

/// True small-scale monospace text (`FontId::monospace(10.0)`), avoiding
/// `RichText::small().monospace()` where `.monospace()` overwrites the small
/// text style back to default `12 pt` monospace.
pub(crate) fn small_mono(text: impl Into<String>) -> egui::RichText {
    egui::RichText::new(text).font(egui::FontId::monospace(10.0))
}

/// Square dark-glass geometric icon button with hover/active states and tooltip.
pub(crate) fn icon_button(
    ui: &mut egui::Ui,
    icon: IconKind,
    active: bool,
    tooltip: &str,
) -> egui::Response {
    icon_button_sized(ui, icon, 28.0, active, true, tooltip)
}

/// Square dark-glass geometric icon button with configurable size & enabled state.
pub(crate) fn icon_button_sized(
    ui: &mut egui::Ui,
    icon: IconKind,
    size: f32,
    active: bool,
    enabled: bool,
    tooltip: &str,
) -> egui::Response {
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, mut resp) = ui.allocate_exact_size(egui::vec2(size, size), sense);
    if enabled && resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        let (fill, border, ink) = if !enabled {
            (
                egui::Color32::TRANSPARENT,
                egui::Stroke::NONE,
                theme::TEXT_MUTED.gamma_multiply(0.45),
            )
        } else if active {
            (
                theme::ACCENT_FILL_SUBTLE,
                egui::Stroke::new(1.0, theme::ACTIVE_BORDER),
                egui::Color32::WHITE,
            )
        } else if resp.is_pointer_button_down_on() {
            (
                theme::SURFACE_ACTIVE,
                egui::Stroke::new(1.0, theme::ACTIVE_BORDER),
                egui::Color32::WHITE,
            )
        } else if resp.hovered() {
            (
                theme::SURFACE_HOVER,
                egui::Stroke::new(1.0, theme::HAIRLINE_BORDER_STRONG),
                theme::TEXT_PRIMARY,
            )
        } else {
            (
                egui::Color32::TRANSPARENT,
                egui::Stroke::NONE,
                theme::TEXT_PRIMARY.gamma_multiply(0.85),
            )
        };
        if fill != egui::Color32::TRANSPARENT {
            painter.rect_filled(rect, theme::RADIUS_CONTROL, fill);
        }
        if border != egui::Stroke::NONE {
            painter.rect_stroke(
                rect,
                theme::RADIUS_CONTROL,
                border,
                egui::StrokeKind::Inside,
            );
        }
        let icon_rect = egui::Rect::from_center_size(rect.center(), egui::vec2(16.0, 16.0));
        paint_icon(painter, icon_rect, icon, ink);
    }
    if !tooltip.is_empty() {
        resp = resp.on_hover_text(tooltip);
    }
    resp
}

/// Compact section header label styled with muted hierarchy ink.
pub(crate) fn section_header(ui: &mut egui::Ui, title: &str) {
    ui.label(
        egui::RichText::new(title)
            .small()
            .strong()
            .color(theme::TEXT_MUTED),
    );
}

/// Canonical warning copy surfaced whenever a vector layer's planar area is
/// computed in `EPSG:3857` (Web Mercator).
pub(super) const WEB_MERCATOR_AREA_WARNING: &str =
    "EPSG:3857 planar area is distorted; prefer WGS84 Geodesic.";

/// Render the canonical `EPSG:3857` planar area distortion warning label.
pub(super) fn show_web_mercator_area_warning(ui: &mut egui::Ui) {
    ui.colored_label(
        super::WARN_TEXT_COLOR,
        egui::RichText::new(WEB_MERCATOR_AREA_WARNING).small(),
    );
}

/// Paint a small rounded square color swatch inline in a horizontal row.
pub(super) fn paint_color_swatch(
    ui: &mut egui::Ui,
    size: f32,
    rounding: f32,
    color: egui::Color32,
) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
    ui.painter().rect_filled(rect, rounding, color);
}

/// Return `true` when a single-line `egui::TextEdit` was submitted by pressing
/// `Enter`.
pub(super) fn submitted_with_enter(ui: &egui::Ui, resp: &egui::Response) -> bool {
    resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))
}

/// Outcome of tracking a drag-editable control (`Slider`, `DragValue`, etc.)
/// so dragging previews continuously without thrashing `session.json` and a
/// no-op click/release without value changes never emits a spurious commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DragCommit {
    None,
    Preview,
    Commit,
}

impl DragCommit {
    /// Convert a drag state into `Some(commit_bool)` when the control either
    /// previewed a live change (`Some(false)`) or finished committing
    /// (`Some(true)`), returning `None` when idle.
    pub(super) const fn into_commit(self) -> Option<bool> {
        match self {
            Self::None => None,
            Self::Preview => Some(false),
            Self::Commit => Some(true),
        }
    }
}

/// Track whether a drag gesture actually mutated a value before committing on
/// release. Persists a single `bool` in `egui` temporary memory keyed by
/// `dirty_id`.
pub(super) fn track_drag_commit(
    ui: &mut egui::Ui,
    dirty_id: egui::Id,
    changed: bool,
    dragged: bool,
    drag_stopped: bool,
) -> DragCommit {
    if changed {
        if dragged {
            ui.data_mut(|d| d.insert_temp(dirty_id, true));
            DragCommit::Preview
        } else {
            ui.data_mut(|d| d.remove::<bool>(dirty_id));
            DragCommit::Commit
        }
    } else if drag_stopped {
        let was_dirty = ui.data(|d| d.get_temp::<bool>(dirty_id)).unwrap_or(false);
        ui.data_mut(|d| d.remove::<bool>(dirty_id));
        if was_dirty {
            DragCommit::Commit
        } else {
            DragCommit::None
        }
    } else {
        DragCommit::None
    }
}

/// Convenience wrapper over [`track_drag_commit`] for an `egui::Response`
/// scoped to `id_salt`.
pub(super) fn track_response_drag_commit(
    ui: &mut egui::Ui,
    id_salt: impl Hash + Debug,
    resp: &egui::Response,
) -> DragCommit {
    let dirty_id = ui.scope_id().with(id_salt);
    track_drag_commit(
        ui,
        dirty_id,
        resp.changed(),
        resp.dragged(),
        resp.drag_stopped(),
    )
}

/// Paint a horizontal linear colormap gradient strip cleanly clipped to `rect`.
pub(super) fn paint_colormap_ramp(
    painter: &egui::Painter,
    rect: egui::Rect,
    colormap: ColormapId,
    invert: bool,
    steps: usize,
) {
    let steps = steps.max(2);
    let seg_w = rect.width() / (steps as f32);
    for i in 0..steps {
        let t = (i as f32) / ((steps - 1) as f32);
        let [r, g, b, _] = sample_colormap_srgb(colormap, t, invert);
        let x0 = rect.left() + (i as f32) * seg_w;
        let x1 = (rect.left() + ((i + 1) as f32) * seg_w + 0.5).min(rect.right());
        let seg =
            egui::Rect::from_min_max(egui::pos2(x0, rect.top()), egui::pos2(x1, rect.bottom()));
        painter.rect_filled(seg, 0.0, egui::Color32::from_rgb(r, g, b));
    }
}

/// Render a compact opacity slider returning `Some((opacity, commit))` only
/// when the value changed or a mutating drag finished.
pub(super) fn show_opacity_slider(
    ui: &mut egui::Ui,
    id_salt: impl Hash + Debug,
    current: f32,
) -> Option<(f32, bool)> {
    let mut opacity = current;
    let mut update = None;
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Opacity").small());
        let resp = ui.add(egui::Slider::new(&mut opacity, 0.0..=1.0).show_value(false));
        if let Some(commit) =
            track_response_drag_commit(ui, ("opacity_drag_dirty", id_salt), &resp).into_commit()
        {
            update = Some((opacity, commit));
        }
        ui.label(small_mono(format!("{:.0}%", opacity * 100.0)));
    });
    update
}

/// Paint an animated indeterminate shimmer bar while a raster overlay is
/// loading or reloading tiles.
pub(super) fn paint_loading_shimmer(ui: &mut egui::Ui) {
    let width = ui.available_width().max(40.0);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 3.0), egui::Sense::hover());
    let t = ui.input(|i| i.time) as f32;
    let phase = (t * 0.9) % 1.0;
    let bar_w = (rect.width() * 0.35).max(16.0);
    let x0 = rect.left() - bar_w + phase * (rect.width() + bar_w);
    let painter = ui.painter();
    painter.rect_filled(rect, 1.5, egui::Color32::from_gray(50));
    let highlight = egui::Rect::from_min_max(
        egui::pos2(x0.max(rect.left()), rect.top()),
        egui::pos2((x0 + bar_w).min(rect.right()), rect.bottom()),
    );
    if highlight.width() > 0.0 {
        painter.rect_filled(highlight, 1.5, egui::Color32::from_rgb(80, 175, 245));
    }
    ui.ctx().request_repaint_after(Duration::from_millis(33));
}
