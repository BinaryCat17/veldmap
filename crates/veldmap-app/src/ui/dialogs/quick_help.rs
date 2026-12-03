//! Centered 3-step plain-language **Quick-Start & Keyboard Shortcuts** modal
//! (`Order::Middle`, `.collapsible(false)`, single title-bar `×`).
//!
//! Strictly presentation-only (`ui_forbidden`-compliant).

use eframe::egui;

use crate::ui::theme;
use crate::ui::widgets::segmented_control;
use crate::ui::{BADGE_CLOUD_COLOR, BADGE_RECIPE_COLOR};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum QuickHelpTab {
    #[default]
    QuickStart,
    Shortcuts,
}

/// Render the centered Quick-Start & Keyboard Shortcuts modal when `*open` is
/// `true`, returning its settled outer [`egui::Rect`] when open.
pub(crate) fn show_quick_help_window(
    ctx: &egui::Context,
    adapter_label: &str,
    open: &mut bool,
) -> Option<egui::Rect> {
    if !*open {
        return None;
    }

    let tab_id = egui::Id::unique("quick_help_active_tab");
    let mut active_tab = ctx.data_mut(|d| *d.get_temp_mut_or_default::<QuickHelpTab>(tab_id));

    let resp = egui::Window::new("Quick-Start & Shortcuts")
        .id(egui::Id::unique("quick_help_modal"))
        .order(egui::Order::Middle)
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .open(open)
        .collapsible(false)
        .resizable(false)
        .default_width(450.0)
        .max_width(470.0)
        .frame(
            egui::Frame::NONE
                .fill(theme::POPUP_MENU_BG)
                .stroke(egui::Stroke::new(1.0, theme::HAIRLINE_BORDER_STRONG))
                .corner_radius(theme::RADIUS_CARD)
                .inner_margin(egui::Margin::same(12)),
        )
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.colored_label(
                    BADGE_RECIPE_COLOR,
                    egui::RichText::new(veldmap_core::APP_NAME).strong(),
                );
                ui.label(
                    egui::RichText::new(format!("GPU: {adapter_label}"))
                        .small()
                        .color(theme::TEXT_MUTED),
                );
            });
            ui.add_space(6.0);

            if let Some(next_tab) = segmented_control(
                ui,
                active_tab,
                &[
                    (QuickHelpTab::QuickStart, "Quick-Start"),
                    (QuickHelpTab::Shortcuts, "Keyboard Shortcuts"),
                ],
            ) {
                active_tab = next_tab;
                ctx.data_mut(|d| d.insert_temp(tab_id, active_tab));
            }
            ui.add_space(6.0);
            ui.separator();
            ui.add_space(4.0);

            match active_tab {
                QuickHelpTab::QuickStart => {
                    for (step, desc) in [
                        (
                            "1. Add Imagery, Terrain, or Boundaries",
                            "Drag-and-drop GeoTIFF, GeoPackage, Shapefile, or GeoJSON files onto the globe, or click '+ Add' in Layers to stream Live Sentinel-2 (10 m), Global Terrain (30 m), search a STAC catalog, or build custom Band Math / Canopy Height.",
                        ),
                        (
                            "2. Switch Indices & Compare Dates",
                            "Change indices (True Color, NDVI, NDWI, NBR) right on any layer card and expand 'Adjust' or 'Overrides' for stretch, terrain relief, NoData, or CRS. Use the bottom Timeline bar and right-edge Swipe tool to compare dates or layers side-by-side.",
                        ),
                        (
                            "3. Inspect, Analyze & Export",
                            "Click anywhere on the globe for Exact Pixel Inspect, open Inspector to run multi-polygon AOI statistics (with optional terrain slope) or filter the attribute table, and export PNG maps, Float32 GeoTIFFs, CSV tables, or .gpkg / .geojson boundaries.",
                        ),
                    ] {
                        ui.colored_label(
                            BADGE_CLOUD_COLOR,
                            egui::RichText::new(step).small().strong(),
                        );
                        ui.label(
                            egui::RichText::new(desc)
                                .small()
                                .color(theme::TEXT_PRIMARY),
                        );
                        ui.add_space(6.0);
                    }
                }
                QuickHelpTab::Shortcuts => {
                    egui::Grid::new("quick_help_shortcuts_grid")
                        .striped(true)
                        .spacing([14.0, 4.0])
                        .show(ui, |ui| {
                            for (keys, action) in [
                                ("1 / 2 / 3 / 4", "Select · Measure · Draw/Edit · Swipe"),
                                ("L / I", "Toggle Layers panel / Inspector panel"),
                                ("Ctrl+K  or  /", "Focus Search bar (places, coords, features)"),
                                ("Left-drag", "Pan / orbit globe"),
                                ("Right-drag / Shift+drag / Q, E", "Rotate heading"),
                                ("WASD / Arrow keys", "Smooth keyboard pan"),
                                ("Scroll / + / -", "Zoom in / out"),
                                ("N", "Reset heading to North"),
                                ("Click globe", "Exact Pixel Inspect & highlight vector feature"),
                                ("Double-click (Draw)", "Finish polygon or line sketch"),
                                ("Right-click globe", "Copy DD / DMS / MGRS coordinates"),
                                ("Ctrl/Cmd + Shift + C", "Quick-copy cursor or center coordinates"),
                                ("F1", "Toggle Quick-Start & Shortcuts"),
                                ("Esc", "Close topmost dialog or exit active tool"),
                            ] {
                                ui.monospace(egui::RichText::new(keys).small().strong());
                                ui.label(egui::RichText::new(action).small());
                                ui.end_row();
                            }
                        });
                }
            }
        });

    resp.map(|r| r.response.rect)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::test_harness::{
        HeadlessUiHarness, VIEWPORT_DESKTOP, assert_finite_panel_rect, output_contains_text,
    };

    #[test]
    fn quick_help_modal_is_centered_has_single_close_and_switches_both_tabs() {
        let mut harness = HeadlessUiHarness::desktop();
        let mut open = true;

        let settled =
            harness.run_two_frames(|ui| show_quick_help_window(ui.ctx(), "Test GPU", &mut open));
        let rect = settled.value.expect("Quick Help modal rect");
        assert_finite_panel_rect(rect, VIEWPORT_DESKTOP);
        assert!(
            (rect.center().x - VIEWPORT_DESKTOP.x * 0.5).abs() <= 4.0,
            "Quick Help modal must be horizontally centered: rect={rect:?}"
        );
        assert!(output_contains_text(
            &settled.output.shapes,
            "1. Add Imagery, Terrain, or Boundaries"
        ));
        assert!(
            !output_contains_text(&settled.output.shapes, "Close"),
            "Quick Help modal must use single title-bar × with no redundant Close button"
        );

        // Switch to Keyboard Shortcuts tab.
        let _ = harness.click_text("Keyboard Shortcuts", |ui| {
            let _ = show_quick_help_window(ui.ctx(), "Test GPU", &mut open);
            Option::<()>::None
        });
        let shortcuts =
            harness.run_two_frames(|ui| show_quick_help_window(ui.ctx(), "Test GPU", &mut open));
        assert!(output_contains_text(
            &shortcuts.output.shapes,
            "Toggle Layers panel / Inspector panel"
        ));
    }
}
