//! Dark-glass visual design system for VeldMap.
//!
//! All translucent surfaces use premultiplied-safe unmultiplied sRGB
//! constructors (`Color32::from_rgba_unmultiplied_const`) for crisp legibility
//! over bright satellite imagery (snow/clouds) and dark orbital views alike.
//!
//! IMPORTANT: [`apply_veldmap_theme`] NEVER calls `ctx.set_fonts(...)` so
//! `build_font_definitions_with_fallback` and user CJK fallback fonts remain
//! completely untouched.

use eframe::egui;

/// Primary floating glass panel fill (`rgba(15, 20, 29, 234)`).
pub(crate) const GLASS_PANEL_BG: egui::Color32 =
    egui::Color32::from_rgba_unmultiplied_const(15, 20, 29, 234);

/// Elevated card fill nested inside floating panels (`rgba(22, 29, 41, 240)`).
pub(crate) const ELEVATED_CARD_BG: egui::Color32 =
    egui::Color32::from_rgba_unmultiplied_const(22, 29, 41, 240);

/// Popup / dropdown menu / modal backdrop fill (`rgba(16, 22, 32, 255)` —
/// fully opaque so floating popovers never bleed Timeline text/ticks through).
pub(crate) const POPUP_MENU_BG: egui::Color32 =
    egui::Color32::from_rgba_unmultiplied_const(16, 22, 32, 255);

/// Deep text input well fill (`rgba(11, 15, 22, 255)`).
pub(crate) const INPUT_WELL_BG: egui::Color32 =
    egui::Color32::from_rgba_unmultiplied_const(11, 15, 22, 255);

/// Slim bottom status bar fill (`rgba(12, 17, 25, 244)`).
pub(crate) const STATUS_BAR_BG: egui::Color32 =
    egui::Color32::from_rgba_unmultiplied_const(12, 17, 25, 244);

/// Subtle hairline border for floating glass cards (`rgba(255, 255, 255, 22)`).
pub(crate) const HAIRLINE_BORDER: egui::Color32 =
    egui::Color32::from_rgba_unmultiplied_const(255, 255, 255, 22);

/// Slightly stronger hairline border for interactive pills, secondary dialog
/// buttons, and floating popup menus (`rgba(210, 224, 245, 72)`).
pub(crate) const HAIRLINE_BORDER_STRONG: egui::Color32 =
    egui::Color32::from_rgba_unmultiplied_const(210, 224, 245, 72);

/// High-contrast inactive control stroke for unchecked checkboxes, slider
/// tracks, combo boxes, and secondary buttons (`rgba(190, 208, 232, 95)`).
pub(crate) const CONTROL_BORDER: egui::Color32 =
    egui::Color32::from_rgba_unmultiplied_const(190, 208, 232, 95);

/// Inactive control well fill (checkboxes, slider rails) with clear contrast
/// against dark-glass panels (`rgba(32, 42, 58, 248)`).
pub(crate) const CONTROL_FILL: egui::Color32 =
    egui::Color32::from_rgba_unmultiplied_const(32, 42, 58, 248);

/// Inactive secondary button fill (`rgba(36, 48, 66, 235)`).
pub(crate) const CONTROL_WEAK_FILL: egui::Color32 =
    egui::Color32::from_rgba_unmultiplied_const(36, 48, 66, 235);

/// Focused / active control border (`rgba(82, 168, 255, 170)`).
pub(crate) const ACTIVE_BORDER: egui::Color32 =
    egui::Color32::from_rgba_unmultiplied_const(82, 168, 255, 170);

/// Primary interactive accent (`#2B7FFF`).
pub(crate) const ACCENT_PRIMARY: egui::Color32 = egui::Color32::from_rgb(0x2B, 0x7F, 0xFF);

/// Hovered primary accent (`#3D8BFF`).
pub(crate) const ACCENT_HOVER: egui::Color32 = egui::Color32::from_rgb(0x3D, 0x8B, 0xFF);

/// Subtle translucent accent wash for active buttons/tabs/selections.
pub(crate) const ACCENT_FILL_SUBTLE: egui::Color32 =
    egui::Color32::from_rgba_unmultiplied_const(43, 127, 255, 52);

/// Primary legibility ink (`#EBF1FA`).
pub(crate) const TEXT_PRIMARY: egui::Color32 = egui::Color32::from_rgb(0xEB, 0xF1, 0xFA);

/// Muted secondary ink (`#8E9AAF`).
pub(crate) const TEXT_MUTED: egui::Color32 = egui::Color32::from_rgb(0x8E, 0x9A, 0xAF);

/// Interactive dark-glass hover fill.
pub(crate) const SURFACE_HOVER: egui::Color32 =
    egui::Color32::from_rgba_unmultiplied_const(34, 45, 63, 242);

/// Interactive dark-glass pressed/active fill.
pub(crate) const SURFACE_ACTIVE: egui::Color32 =
    egui::Color32::from_rgba_unmultiplied_const(44, 60, 84, 248);

/// Standard corner radius (pt) for floating workstation panels & pills.
pub(crate) const RADIUS_CARD: f32 = 8.0;

/// Corner radius (pt) for nested cards & interactive controls.
pub(crate) const RADIUS_CONTROL: f32 = 5.0;

/// Canonical dimmed backdrop scrim color for blocking modal dialogs.
pub(crate) const MODAL_BACKDROP_COLOR: egui::Color32 = egui::Color32::from_black_alpha(132);

/// Canonical opaque dark-glass card frame shared by all blocking modal dialogs.
pub(crate) fn modal_card_frame() -> egui::Frame {
    egui::Frame::NONE
        .fill(POPUP_MENU_BG)
        .stroke(egui::Stroke::new(1.0, HAIRLINE_BORDER_STRONG))
        .corner_radius(RADIUS_CARD)
        .inner_margin(egui::Margin::same(14))
}

/// Result of painting a full-viewport blocking modal backdrop scrim on
/// `Order::Middle`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ModalScrim {
    /// `true` if the user clicked the dimmed backdrop outside the modal while
    /// no `ComboBox` / menu popup was open.
    pub(crate) clicked: bool,
    /// `Order::Middle` layer ID of the scrim, passed to [`raise_modal_layer`].
    pub(crate) layer_id: egui::LayerId,
}

/// Paint a full-viewport dimmed backdrop scrim on `Order::Middle` behind a
/// blocking `Order::Middle` modal dialog so globe and sibling-window
/// interactions behind the modal are cleanly blocked.
///
/// Always pair with [`raise_modal_layer`] right after rendering the modal
/// `Window` so the scrim stays strictly above sibling `Order::Middle` windows
/// (`Point Readout`, `Band Math Builder`, `Feature Properties`), the active
/// modal stays directly above its scrim, and `Order::Foreground` popups
/// (`ComboBox` / `Popup`) always render and hit-test strictly above the modal.
pub(crate) fn modal_backdrop_scrim(ctx: &egui::Context, id_salt: &str) -> ModalScrim {
    let screen = ctx.content_rect();
    let resp = egui::Area::new(egui::Id::unique(("modal_backdrop_scrim", id_salt)))
        .order(egui::Order::Middle)
        .fixed_pos(screen.min)
        .interactable(true)
        .show(ctx, |ui| {
            let (rect, response) =
                ui.allocate_exact_size(screen.size(), egui::Sense::click_and_drag());
            ui.painter().rect_filled(rect, 0.0, MODAL_BACKDROP_COLOR);
            response
        });
    let scrim_layer_id = resp.response.layer_id;
    ctx.move_to_top(scrim_layer_id);
    ModalScrim {
        clicked: resp.inner.clicked() && !egui::Popup::is_any_open(ctx),
        layer_id: scrim_layer_id,
    }
}

/// Raise an `Order::Middle` blocking modal strictly above its `Order::Middle`
/// dimmed backdrop scrim (and both strictly above sibling `Order::Middle`
/// windows) while leaving `Order::Foreground` popups (`ComboBox`, menus)
/// architecturally above the modal.
pub(crate) fn raise_modal_layer(
    ctx: &egui::Context,
    scrim_layer_id: egui::LayerId,
    modal_layer_id: egui::LayerId,
) {
    ctx.move_to_top(scrim_layer_id);
    ctx.move_to_top(modal_layer_id);
    ctx.set_sublayer(scrim_layer_id, modal_layer_id);
}

/// Render a uniform blocking-modal header row with bold title on the left and
/// a flush-right `22 pt` `×` icon close button (omitted when `closable == false`,
/// e.g. while a background GeoTIFF export is running).
///
/// Returns `true` when the `×` close button was clicked.
pub(crate) fn show_modal_header(
    ui: &mut egui::Ui,
    title: &str,
    close_tooltip: &str,
    closable: bool,
) -> bool {
    let mut close_clicked = false;
    egui::Sides::new().shrink_left().show(
        ui,
        |ui| {
            ui.label(egui::RichText::new(title).strong().color(TEXT_PRIMARY));
        },
        |ui| {
            if closable
                && crate::ui::widgets::icon_button_sized(
                    ui,
                    crate::ui::icons::IconKind::Close,
                    22.0,
                    false,
                    true,
                    close_tooltip,
                )
                .clicked()
            {
                close_clicked = true;
            }
        },
    );
    close_clicked
}

/// Check whether unmodified `Escape` should dismiss a standalone blocking modal
/// (yielding to any open `ComboBox` / menu popup).
pub(crate) fn modal_escape_pressed(ctx: &egui::Context) -> bool {
    !egui::Popup::is_any_open(ctx)
        && ctx.input(|i| i.modifiers.is_none() && i.key_pressed(egui::Key::Escape))
}

/// Paint a translucent dark-glass card with an inside-stroked hairline border.
pub(crate) fn paint_glass_card(painter: &egui::Painter, rect: egui::Rect, radius: f32) {
    painter.rect_filled(rect, radius, GLASS_PANEL_BG);
    painter.rect_stroke(
        rect,
        radius,
        egui::Stroke::new(1.0, HAIRLINE_BORDER),
        egui::StrokeKind::Inside,
    );
}

/// Apply the VeldMap dark-glass visual theme once on startup.
///
/// Strictly modifies visuals and spacing — NEVER touches font definitions.
pub(crate) fn apply_veldmap_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = GLASS_PANEL_BG;
    visuals.window_fill = POPUP_MENU_BG;
    visuals.window_stroke = egui::Stroke::new(1.0, HAIRLINE_BORDER_STRONG);
    visuals.window_corner_radius = egui::CornerRadius::same(RADIUS_CARD as u8);
    visuals.menu_corner_radius = egui::CornerRadius::same(RADIUS_CARD as u8);
    visuals.window_shadow = egui::Shadow {
        offset: [0, 6],
        blur: 18,
        spread: 0,
        color: egui::Color32::from_black_alpha(110),
    };
    visuals.popup_shadow = egui::Shadow {
        offset: [0, 4],
        blur: 14,
        spread: 0,
        color: egui::Color32::from_black_alpha(120),
    };
    visuals.extreme_bg_color = INPUT_WELL_BG;
    visuals.faint_bg_color = egui::Color32::from_rgba_unmultiplied_const(255, 255, 255, 10);
    visuals.code_bg_color = INPUT_WELL_BG;
    visuals.override_text_color = Some(TEXT_PRIMARY);
    visuals.hyperlink_color = ACCENT_HOVER;
    visuals.selection = egui::style::Selection {
        bg_fill: ACCENT_FILL_SUBTLE,
        stroke: egui::Stroke::new(1.0, ACTIVE_BORDER),
    };

    let ctrl_radius = egui::CornerRadius::same(RADIUS_CONTROL as u8);

    visuals.widgets.noninteractive.bg_fill = GLASS_PANEL_BG;
    visuals.widgets.noninteractive.weak_bg_fill = GLASS_PANEL_BG;
    visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0, HAIRLINE_BORDER);
    visuals.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.noninteractive.corner_radius = ctrl_radius;

    visuals.widgets.inactive.bg_fill = CONTROL_FILL;
    visuals.widgets.inactive.weak_bg_fill = CONTROL_WEAK_FILL;
    visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0, CONTROL_BORDER);
    visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.inactive.corner_radius = ctrl_radius;

    visuals.widgets.hovered.bg_fill = SURFACE_HOVER;
    visuals.widgets.hovered.weak_bg_fill = SURFACE_HOVER;
    visuals.widgets.hovered.bg_stroke = egui::Stroke::new(
        1.0,
        egui::Color32::from_rgba_unmultiplied_const(210, 226, 248, 150),
    );
    visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.0, egui::Color32::WHITE);
    visuals.widgets.hovered.corner_radius = ctrl_radius;

    visuals.widgets.active.bg_fill = SURFACE_ACTIVE;
    visuals.widgets.active.weak_bg_fill = SURFACE_ACTIVE;
    visuals.widgets.active.bg_stroke = egui::Stroke::new(1.0, ACTIVE_BORDER);
    visuals.widgets.active.fg_stroke = egui::Stroke::new(1.0, egui::Color32::WHITE);
    visuals.widgets.active.corner_radius = ctrl_radius;

    visuals.widgets.open.bg_fill = SURFACE_ACTIVE;
    visuals.widgets.open.weak_bg_fill = SURFACE_ACTIVE;
    visuals.widgets.open.bg_stroke = egui::Stroke::new(1.0, ACTIVE_BORDER);
    visuals.widgets.open.fg_stroke = egui::Stroke::new(1.0, egui::Color32::WHITE);
    visuals.widgets.open.corner_radius = ctrl_radius;

    ctx.global_style_mut(|style| {
        style.visuals = visuals;
        style.spacing.item_spacing = egui::vec2(6.0, 4.0);
        style.spacing.button_padding = egui::vec2(7.0, 3.0);
        style.spacing.window_margin = egui::Margin::same(10);
        style.spacing.menu_margin = egui::Margin::same(6);
        style.spacing.combo_height = 240.0;
    });
}

#[cfg(test)]
mod tests {
    use eframe::egui;

    use super::{GLASS_PANEL_BG, INPUT_WELL_BG, TEXT_PRIMARY, apply_veldmap_theme};

    #[test]
    fn apply_veldmap_theme_sets_dark_glass_visuals_without_clobbering_fonts() {
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::fonts::build_font_definitions());
        apply_veldmap_theme(&ctx);

        let style = ctx.global_style();
        assert!(style.visuals.dark_mode);
        assert_eq!(style.visuals.panel_fill, GLASS_PANEL_BG);
        assert_eq!(style.visuals.extreme_bg_color, INPUT_WELL_BG);
        assert_eq!(style.visuals.override_text_color, Some(TEXT_PRIMARY));
    }
}
