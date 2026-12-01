//! Lean in-app **Keyboard Shortcuts & Quick-Start Help** popover replacing
//! reliance on the hidden brand hover tooltip in `ui/toolbar.rs`.
//!
//! Strictly presentation-only (`ui_forbidden`-compliant).

use eframe::egui;

use super::super::{BADGE_CLOUD_COLOR, BADGE_RECIPE_COLOR};

/// Render the Quick-Start & Keyboard Shortcuts floating window when `*open` is
/// `true`, returning its settled outer [`egui::Rect`] when open.
pub(crate) fn show_quick_help_window(
    ctx: &egui::Context,
    adapter_label: &str,
    open: &mut bool,
) -> Option<egui::Rect> {
    if !*open {
        return None;
    }

    let mut close_clicked = false;
    let resp = egui::Window::new("Quick-Start & Keyboard Shortcuts")
        .open(open)
        .collapsible(false)
        .resizable(false)
        .default_width(430.0)
        .show(ctx, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(
                    BADGE_RECIPE_COLOR,
                    egui::RichText::new(veldmap_core::APP_NAME).strong(),
                );
                ui.weak(egui::RichText::new(format!("GPU: {adapter_label}")).small());
            });
            ui.separator();

            ui.strong("Quick-Start Workflow");
            ui.add_space(2.0);
            for (step, desc) in [
                (
                    "1. Open or Pick a Site",
                    "Choose a Starter Site (Agronomy, Forestry, Cadastral) in Lenses & Sources, or drag-and-drop GeoTIFF / GPKG / SHP / GeoJSON files onto the globe.",
                ),
                (
                    "2. Switch Lenses & Drape",
                    "Pick 1-click optical Lenses (NDVI, NDRE, NDMI, NBR) and toggle independent Terrain Drape (Hillshade / Slope / Aspect). Expand inline ▸ chevrons for Contrast, QA, or CRS.",
                ),
                (
                    "3. Compare & Inspect",
                    "Use Compare A↔B with Pre (A) | Post (B) ticks on the Timeline Ribbon for Swipe or dNBR change maps. Click anywhere on the globe for native f64 Inspect & 1D Time-Series.",
                ),
                (
                    "4. EO Tools & Exports",
                    "Open optional dockable EO Tools (STAC Browser, Custom BandExpr / CHM Builder, Raw Layer Stack) from the toolbar or sidebar; export PNG, Float32 GeoTIFF, or CSV anytime.",
                ),
            ] {
                ui.horizontal_wrapped(|ui| {
                    ui.colored_label(BADGE_CLOUD_COLOR, egui::RichText::new(step).small().strong());
                    ui.label(egui::RichText::new(desc).small());
                });
            }

            ui.add_space(6.0);
            ui.separator();
            ui.strong("Navigation & Shortcuts");
            ui.add_space(2.0);
            egui::Grid::new("quick_help_shortcuts_grid")
                .striped(true)
                .spacing([12.0, 3.0])
                .show(ui, |ui| {
                    for (keys, action) in [
                        ("Left-drag", "Orbit / pan globe"),
                        ("Right-drag / Shift+drag / Q, E", "Rotate heading"),
                        ("WASD / Arrow keys", "Smooth keyboard pan"),
                        ("Scroll / + / -", "Zoom in / out"),
                        ("N", "Reset heading to North"),
                        ("Click globe", "Native f64 Inspect Point + highlight feature"),
                        ("Right-click globe", "Copy DD / DMS / MGRS coordinates"),
                        ("Ctrl/Cmd + Shift + C", "Quick-copy cursor or center DD coordinates"),
                        ("F1", "Toggle Quick-Start & Shortcuts help"),
                        ("Esc", "Exit Swipe / Measure / AOI or close popovers"),
                    ] {
                        ui.monospace(egui::RichText::new(keys).small().strong());
                        ui.label(egui::RichText::new(action).small());
                        ui.end_row();
                    }
                });

            ui.add_space(6.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Close").clicked() {
                    close_clicked = true;
                }
            });
        });

    if close_clicked {
        *open = false;
    }
    resp.map(|r| r.response.rect)
}
