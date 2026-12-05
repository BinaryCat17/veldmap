//! Centered plain-language **Quick-Start & Keyboard Shortcuts** modal
//! (`egui::Modal` with subtle dimmed backdrop scrim, Globe Controls card,
//! plain-English descriptions of acronyms, Edit & Timeline shortcuts, and a
//! bottom `Close` button).
//!
//! Strictly presentation-only (`ui_forbidden`-compliant).

use eframe::egui;

use crate::ui::icons::IconKind;
use crate::ui::theme;
use crate::ui::widgets::{
    elevated_card_frame, icon_button_sized, primary_button, segmented_control, small_mono,
};
use crate::ui::{BADGE_CLOUD_COLOR, BADGE_RECIPE_COLOR};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum QuickHelpTab {
    #[default]
    QuickStart,
    Shortcuts,
}

/// Render the centered Quick-Start & Keyboard Shortcuts modal with a subtle
/// dimmed backdrop scrim when `*open` is `true`, returning its settled outer
/// [`egui::Rect`] when open.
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
    let mut close_clicked = false;

    let modal = egui::Modal::new(egui::Id::unique("quick_help_modal"))
        .backdrop_color(egui::Color32::from_black_alpha(130))
        .frame(
            egui::Frame::NONE
                .fill(theme::POPUP_MENU_BG)
                .stroke(egui::Stroke::new(1.0, theme::HAIRLINE_BORDER_STRONG))
                .corner_radius(theme::RADIUS_CARD)
                .inner_margin(egui::Margin::same(14)),
        );

    let resp = modal.show(ctx, |ui| {
        ui.set_width(470.0);

        egui::Sides::new().shrink_left().show(
            ui,
            |ui| {
                ui.horizontal(|ui| {
                    ui.colored_label(
                        BADGE_RECIPE_COLOR,
                        egui::RichText::new(veldmap_core::APP_NAME).strong(),
                    );
                    ui.label(
                        egui::RichText::new(format!("Quick-Start & Shortcuts · GPU: {adapter_label}"))
                            .small()
                            .color(theme::TEXT_MUTED),
                    );
                });
            },
            |ui| {
                if icon_button_sized(
                    ui,
                    IconKind::Close,
                    22.0,
                    false,
                    true,
                    "Close Quick-Start & Shortcuts (Esc)",
                )
                .clicked()
                {
                    close_clicked = true;
                }
            },
        );
        ui.add_space(6.0);

        elevated_card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(
                    BADGE_CLOUD_COLOR,
                    egui::RichText::new("Globe Controls:").small().strong(),
                );
                ui.label(
                    egui::RichText::new(
                        "Drag to pan · Scroll to zoom · Right-drag to rotate · Click North compass to reset",
                    )
                    .small()
                    .color(theme::TEXT_PRIMARY),
                );
            });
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
                        "Drag-and-drop GeoTIFF imagery or GeoPackage (.gpkg), Shapefile (.shp), and GeoJSON boundary files onto the globe, or click '+ Add' in Layers to stream Live Sentinel-2 (10 m satellite imagery), Global Terrain (30 m elevation), search a STAC satellite catalog, or build custom Band Math / Canopy Height layers.",
                    ),
                    (
                        "2. Switch Indices & Compare Dates",
                        "Switch optical indices right on any layer card — True Color, NDVI (vegetation health), NDWI (surface water), or NBR (burn severity) — and expand 'Style' or open '⋯' for stretch, terrain relief, NoData, or coordinate system (CRS). Use the bottom Timeline bar and right-edge Swipe tool to compare dates or layers side-by-side.",
                    ),
                    (
                        "3. Inspect, Analyze & Export",
                        "Click anywhere on the globe to inspect exact pixel values and vector properties. Open Inspector to compute multi-polygon Area of Interest (AOI) zonal statistics (with optional terrain slope) or plot 1D seasonal pixel time-series, and export PNG maps, Float32 GeoTIFFs, CSV tables, or .gpkg / .geojson boundaries.",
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
                            ("Ctrl+O", "Open file(s) or .veldmap.json project"),
                            ("Ctrl+S", "Save project (or save active edited vector)"),
                            ("Ctrl+Q", "Quit VeldMap"),
                            ("1 / 2 / 3 / 4", "Select · Measure · Draw/Edit · Swipe"),
                            ("L / I", "Toggle Layers panel / Inspector panel"),
                            ("Ctrl+K  or  /", "Focus Search bar (places, coords, features)"),
                            ("Left-drag", "Pan / orbit globe"),
                            ("Right-drag / Shift+drag / Q, E", "Rotate heading"),
                            ("WASD / Arrow keys", "Smooth keyboard pan"),
                            ("Scroll / + / -", "Zoom in / out"),
                            ("N", "Reset heading to North"),
                            ("Click globe", "Exact Pixel Inspect & highlight vector feature"),
                            ("Right-click globe", "Copy DD / DMS / MGRS coordinates"),
                            ("Ctrl/Cmd + Shift + C", "Quick-copy cursor or center coordinates"),
                            ("Enter / Double-click (Edit)", "Finish polygon or line sketch"),
                            ("Delete / Backspace (Edit)", "Delete selected vertex or feature"),
                            ("Ctrl+Z / Ctrl+Y (Edit)", "Undo / Redo boundary edit"),
                            ("[ / ]  or  Alt + ← / →", "Step previous / next pass (Timeline)"),
                            ("F1", "Toggle Quick-Start & Shortcuts"),
                            ("Esc", "Close topmost dialog or exit active tool"),
                        ] {
                            ui.label(small_mono(keys).strong());
                            ui.label(egui::RichText::new(action).small());
                            ui.end_row();
                        }
                    });
            }
        }

        ui.add_space(6.0);
        ui.separator();
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if primary_button(ui, "Close").clicked() {
                close_clicked = true;
            }
        });
    });

    if close_clicked || resp.should_close() {
        *open = false;
    }
    Some(resp.response.rect)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::test_harness::{
        HeadlessUiHarness, VIEWPORT_DESKTOP, assert_finite_panel_rect, output_contains_text,
    };

    #[test]
    fn quick_help_modal_renders_globe_controls_switches_tabs_and_closes_via_button() {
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
            "Drag to pan · Scroll to zoom · Right-drag to rotate · Click North compass to reset"
        ));
        assert!(output_contains_text(
            &settled.output.shapes,
            "1. Add Imagery, Terrain, or Boundaries"
        ));
        assert!(output_contains_text(&settled.output.shapes, "Close"));

        // Switch to Keyboard Shortcuts tab and verify Edit & Timeline shortcuts.
        let _ = harness.click_text("Keyboard Shortcuts", |ui| {
            let _ = show_quick_help_window(ui.ctx(), "Test GPU", &mut open);
            Option::<()>::None
        });
        let shortcuts =
            harness.run_two_frames(|ui| show_quick_help_window(ui.ctx(), "Test GPU", &mut open));
        assert!(output_contains_text(&shortcuts.output.shapes, "Ctrl+O"));
        assert!(output_contains_text(&shortcuts.output.shapes, "Ctrl+S"));
        assert!(output_contains_text(&shortcuts.output.shapes, "Ctrl+Q"));
        assert!(output_contains_text(
            &shortcuts.output.shapes,
            "Toggle Layers panel / Inspector panel"
        ));
        assert!(output_contains_text(
            &shortcuts.output.shapes,
            "Ctrl+Z / Ctrl+Y (Edit)"
        ));
        assert!(output_contains_text(
            &shortcuts.output.shapes,
            "[ / ]  or  Alt + ← / →"
        ));

        // Clicking bottom Close button closes the modal.
        let _ = harness.click_text("Close", |ui| {
            let _ = show_quick_help_window(ui.ctx(), "Test GPU", &mut open);
            Option::<()>::None
        });
        assert!(!open, "bottom Close button must close Quick-Start modal");
    }
}
