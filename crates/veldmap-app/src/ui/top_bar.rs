//! Strict non-wrapping 3-zone floating Top Bar (`38 pt` tall, `10 pt` margins,
//! `Order::Background` + `.interactable(true)`):
//! - Left zone: `VeldMap` | `File ▾` | `Map ▾`
//! - Center zone: `Omnibar` (`280–360 pt`, Enter submits, NO `"Go"` button)
//! - Right zone: `[Layers (N)]` · `[Inspector]` | `[⚙]` · `[?]`
//!
//! Strictly action-only (`ui_forbidden`-compliant).

use std::path::PathBuf;

use eframe::egui;

use crate::format;
use crate::format::display_name_from_path;
use crate::storage::session::{CameraBookmark, MAX_BOOKMARKS};
use crate::storage::settings::BasemapSelection;

use super::icons::{IconKind, paint_icon};
use super::omnibar::{OmnibarAction, OmnibarInputs, OmnibarUiState, show_omnibar};
use super::shell::{SHELL_MARGIN_PT, TOP_BAR_HEIGHT_PT};
use super::theme;
use super::widgets::{icon_button, section_header, submitted_with_enter};
use super::{WARN_TEXT_COLOR, WorkspaceCommand};

/// User intent emitted by the floating Top Bar and applied by `VeldmapApp`.
#[derive(Clone, Debug)]
pub(crate) enum TopBarAction {
    Workspace(WorkspaceCommand),
    OpenTimelineFolderDialog,
    OpenPathPrompt,
    OpenRecentFile(PathBuf),
    ClearRecentFiles,
    SaveProjectDialog,
    OpenProjectDialog,
    OpenExportPngModal,
    ToggleLayersPanel,
    ToggleInspectorPanel,
    ToggleSettings,
    ToggleQuickHelp,
    ShowUnavailableSessionLayers,
    SelectBasemap(BasemapSelection),
    ConfigureCustomXyz,
    SetGraticule(bool),
    SaveBookmark(String),
    GoToBookmark(CameraBookmark),
    DeleteBookmark(usize),
    Omnibar(OmnibarAction),
}

/// Read-only inputs rendered by [`show_top_bar`].
#[derive(Clone, Copy)]
pub(crate) struct TopBarInputs<'a> {
    pub(crate) active_basemap: BasemapSelection,
    pub(crate) custom_xyz_configured: bool,
    pub(crate) show_graticule: bool,
    pub(crate) adapter_label: &'a str,
    pub(crate) visible_source_count: usize,
    pub(crate) raster_layer_count: usize,
    pub(crate) unavailable_layer_count: usize,
    pub(crate) layers_open: bool,
    pub(crate) inspector_open: bool,
    pub(crate) settings_open: bool,
    pub(crate) help_open: bool,
    pub(crate) recent_files: &'a [PathBuf],
    pub(crate) bookmarks: &'a [CameraBookmark],
    pub(crate) omnibar: OmnibarInputs<'a>,
}

/// Transient UI state for the floating Top Bar (Omnibar + Bookmark name input).
#[derive(Clone, Debug, Default)]
pub(crate) struct TopBarState {
    pub(crate) omnibar: OmnibarUiState,
    bookmark_name: String,
    #[cfg(test)]
    pub(crate) last_omnibar_rect: Option<egui::Rect>,
}

fn show_file_menu(ui: &mut egui::Ui, inputs: TopBarInputs<'_>, actions: &mut Vec<TopBarAction>) {
    ui.menu_button("File ▾", |ui| {
        if ui
            .button("Open File(s)…")
            .on_hover_text(
                "Open local GeoTIFF / world-file PNG or JPEG / GeoJSON / Shapefile / GeoPackage / .veldmap.json",
            )
            .clicked()
        {
            actions.push(TopBarAction::Workspace(WorkspaceCommand::OpenFileDialog));
            ui.close();
        }
        if ui
            .button("Open Folder Timeline…")
            .on_hover_text("Open a local folder of dated rasters as a multi-epoch Timeline")
            .clicked()
        {
            actions.push(TopBarAction::OpenTimelineFolderDialog);
            ui.close();
        }
        if ui
            .button("Open by Path…")
            .on_hover_text("Type or paste a local file path directly")
            .clicked()
        {
            actions.push(TopBarAction::OpenPathPrompt);
            ui.close();
        }
        ui.menu_button("Recent", |ui| {
            if inputs.recent_files.is_empty() {
                ui.label(egui::RichText::new("No recent files").small().color(theme::TEXT_MUTED));
            } else {
                for path in inputs.recent_files {
                    let label = display_name_from_path(path);
                    if ui
                        .button(&label)
                        .on_hover_text(path.display().to_string())
                        .clicked()
                    {
                        actions.push(TopBarAction::OpenRecentFile(path.clone()));
                        ui.close();
                    }
                }
                ui.separator();
                if ui.button("Clear Recent").clicked() {
                    actions.push(TopBarAction::ClearRecentFiles);
                    ui.close();
                }
            }
        });
        ui.separator();
        if ui
            .button("Save Project (.veldmap.json)…")
            .on_hover_text(
                "Save layers, sanitized cloud COGs, Band Math recipes, swipe & camera pose",
            )
            .clicked()
        {
            actions.push(TopBarAction::SaveProjectDialog);
            ui.close();
        }
        if ui
            .button("Open Project (.veldmap.json)…")
            .on_hover_text("Load a saved .veldmap.json workspace project")
            .clicked()
        {
            actions.push(TopBarAction::OpenProjectDialog);
            ui.close();
        }
        ui.separator();
        if ui
            .button("Export PNG…")
            .on_hover_text(
                "Export the current globe viewport as a cartographic PNG with optional overlays",
            )
            .clicked()
        {
            actions.push(TopBarAction::OpenExportPngModal);
            ui.close();
        }
        if ui
            .add_enabled(
                inputs.raster_layer_count > 0,
                egui::Button::new("Export GeoTIFF…"),
            )
            .on_hover_text(
                "Export a scientific band, Band Math index, or Timeline diff as a Float32 GeoTIFF",
            )
            .clicked()
        {
            actions.push(TopBarAction::Workspace(WorkspaceCommand::OpenExportGeoTiff(
                None,
            )));
            ui.close();
        }
    });
}

fn show_map_menu(
    ui: &mut egui::Ui,
    inputs: TopBarInputs<'_>,
    state: &mut TopBarState,
    actions: &mut Vec<TopBarAction>,
) {
    ui.menu_button("Map ▾", |ui| {
        section_header(ui, "BASEMAP");
        for option in BasemapSelection::ALL {
            let active = option == inputs.active_basemap;
            if ui.selectable_label(active, option.label()).clicked() && !active {
                if option == BasemapSelection::CustomXyz && !inputs.custom_xyz_configured {
                    actions.push(TopBarAction::ConfigureCustomXyz);
                } else {
                    actions.push(TopBarAction::SelectBasemap(option));
                }
                ui.close();
            }
        }

        ui.separator();
        let mut show_graticule = inputs.show_graticule;
        if ui.checkbox(&mut show_graticule, "Graticule").changed() {
            actions.push(TopBarAction::SetGraticule(show_graticule));
        }

        ui.separator();
        section_header(ui, "BOOKMARKS");
        let at_cap = inputs.bookmarks.len() >= MAX_BOOKMARKS;
        ui.horizontal(|ui| {
            let bm_resp = ui.add(
                egui::TextEdit::singleline(&mut state.bookmark_name)
                    .desired_width(136.0)
                    .hint_text("Bookmark current view…"),
            );
            let enter = submitted_with_enter(ui, &bm_resp);
            let save_clicked = ui
                .add_enabled(!at_cap, egui::Button::new("Save"))
                .on_disabled_hover_text(format!(
                    "Bookmark limit reached ({MAX_BOOKMARKS}); delete one to add more."
                ))
                .clicked();
            if !at_cap && (save_clicked || enter) {
                let name = state.bookmark_name.trim().to_owned();
                actions.push(TopBarAction::SaveBookmark(name));
                state.bookmark_name.clear();
            }
        });

        if inputs.bookmarks.is_empty() {
            ui.label(
                egui::RichText::new("No saved camera bookmarks")
                    .small()
                    .color(theme::TEXT_MUTED),
            );
        } else {
            for (idx, bm) in inputs.bookmarks.iter().enumerate() {
                ui.horizontal(|ui| {
                    let tip = format!(
                        "{} · Alt {} · Hdg {:.1}°",
                        format::format_lat_lon(bm.pose.lat_deg, bm.pose.lon_deg),
                        format::format_distance_m(bm.pose.height_m),
                        bm.pose.heading_deg
                    );
                    if ui.button(&bm.name).on_hover_text(tip).clicked() {
                        actions.push(TopBarAction::GoToBookmark(bm.clone()));
                        ui.close();
                    }
                    if ui
                        .small_button("×")
                        .on_hover_text("Delete bookmark")
                        .clicked()
                    {
                        actions.push(TopBarAction::DeleteBookmark(idx));
                    }
                });
            }
        }
    });
}

fn show_panel_toggle_chip(
    ui: &mut egui::Ui,
    icon: IconKind,
    label: &str,
    active: bool,
    tooltip: &str,
) -> egui::Response {
    let fill = if active {
        theme::ACCENT_FILL_SUBTLE
    } else {
        egui::Color32::TRANSPARENT
    };
    let stroke = if active {
        egui::Stroke::new(1.0, theme::ACTIVE_BORDER)
    } else {
        egui::Stroke::new(1.0, theme::HAIRLINE_BORDER)
    };
    let text_color = if active {
        egui::Color32::WHITE
    } else {
        theme::TEXT_PRIMARY
    };
    let frame_resp = egui::Frame::NONE
        .fill(fill)
        .stroke(stroke)
        .corner_radius(theme::RADIUS_CONTROL)
        .inner_margin(egui::Margin::symmetric(8, 3))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                let (icon_rect, _) =
                    ui.allocate_exact_size(egui::vec2(14.0, 14.0), egui::Sense::hover());
                paint_icon(ui.painter(), icon_rect, icon, text_color);
                ui.label(
                    egui::RichText::new(label)
                        .small()
                        .strong()
                        .color(text_color),
                );
            });
        })
        .response;
    let resp = ui
        .interact(
            frame_resp.rect,
            ui.scope_id().with(("top_bar_chip", label)),
            egui::Sense::click(),
        )
        .on_hover_text(tooltip);
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        if !active {
            ui.painter().rect_stroke(
                frame_resp.rect,
                theme::RADIUS_CONTROL,
                egui::Stroke::new(1.0, theme::HAIRLINE_BORDER_STRONG),
                egui::StrokeKind::Inside,
            );
        }
    }
    resp
}

/// Render the strict non-wrapping 3-zone floating Top Bar (`38 pt` tall,
/// `10 pt` margins, `Order::Background` + `.interactable(true)`), returning
/// `(actions, bar_rect)`.
pub(crate) fn show_top_bar(
    ctx: &egui::Context,
    viewport_rect: egui::Rect,
    inputs: TopBarInputs<'_>,
    state: &mut TopBarState,
) -> (Vec<TopBarAction>, egui::Rect) {
    let mut actions = Vec::new();
    let bar_w = (viewport_rect.width() - SHELL_MARGIN_PT * 2.0).max(320.0);
    let pos = egui::pos2(
        viewport_rect.left() + SHELL_MARGIN_PT,
        viewport_rect.top() + SHELL_MARGIN_PT,
    );

    let area_resp = egui::Area::new(egui::Id::unique("floating_top_bar"))
        .order(egui::Order::Background)
        .fixed_pos(pos)
        .constrain_to(viewport_rect)
        .interactable(true)
        .show(ctx, |ui| {
            let bar_frame = egui::Frame::NONE
                .fill(theme::GLASS_PANEL_BG)
                .stroke(egui::Stroke::new(1.0, theme::HAIRLINE_BORDER))
                .corner_radius(theme::RADIUS_CARD)
                .inner_margin(egui::Margin::symmetric(10, 4));
            bar_frame
                .show(ui, |ui| {
                    let inner_w = (bar_w - 20.0).max(300.0);
                    let inner_h = (TOP_BAR_HEIGHT_PT - 8.0).max(26.0);
                    ui.set_min_size(egui::vec2(inner_w, inner_h));
                    ui.set_max_size(egui::vec2(inner_w, inner_h));

                    // Single-row strictly non-wrapping 3-zone layout.
                    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);

                    // Compute balanced Omnibar width (up to 400 pt on viewports
                    // >= 1200 pt so placeholder never clips, smoothly yielding
                    // below 360 pt at 900–1024 px and when the Missing badge is
                    // visible so Zone 3 never overlaps Omnibar).
                    let max_omnibar_w = if viewport_rect.width() >= 1200.0 {
                        400.0
                    } else {
                        360.0
                    };
                    let reserved_sides = if inputs.unavailable_layer_count > 0 {
                        588.0
                    } else {
                        508.0
                    };
                    let target_omnibar_w = (inner_w - reserved_sides).clamp(140.0, max_omnibar_w);

                    let bar_inner_rect = ui.max_rect();
                    ui.horizontal_centered(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;

                        // Zone 1 (Left): VeldMap | File ▾ | Map ▾
                        ui.label(
                            egui::RichText::new(veldmap_core::APP_NAME)
                                .strong()
                                .color(theme::TEXT_PRIMARY),
                        )
                        .on_hover_text(format!(
                            "GPU: {}\nPress F1 or click '?' for Quick-Start & Shortcuts",
                            inputs.adapter_label
                        ));
                        ui.separator();
                        show_file_menu(ui, inputs, &mut actions);
                        show_map_menu(ui, inputs, state, &mut actions);
                        let left_end_x = ui.cursor().left();

                        // Estimate right zone width so Center Omnibar sits centered in
                        // the bar while never colliding with Left or Right zones.
                        let right_est_w = if inputs.unavailable_layer_count > 0 {
                            368.0
                        } else {
                            288.0
                        };
                        let right_zone_left =
                            (bar_inner_rect.right() - right_est_w).max(left_end_x + 8.0);
                        let desired_center_left = bar_inner_rect.center().x - target_omnibar_w * 0.5;
                        let omnibar_left = desired_center_left
                            .max(left_end_x + 8.0)
                            .min((right_zone_left - target_omnibar_w - 8.0).max(left_end_x + 8.0));
                        let lead_gap = (omnibar_left - left_end_x).max(0.0);
                        if lead_gap > 0.5 {
                            ui.add_space(lead_gap);
                        }

                        // Zone 2 (Center): Omnibar (Enter submits, NO Go button)
                        let fitted_omnibar_w = (right_zone_left - ui.cursor().left() - 8.0)
                            .min(target_omnibar_w)
                            .max(140.0);
                        let mut omnibar_actions = Vec::new();
                        let omnibar_rect = show_omnibar(
                            ui,
                            inputs.omnibar,
                            fitted_omnibar_w,
                            &mut state.omnibar,
                            &mut omnibar_actions,
                        );
                        #[cfg(test)]
                        {
                            state.last_omnibar_rect = Some(omnibar_rect);
                        }
                        #[cfg(not(test))]
                        let _ = omnibar_rect;
                        actions.extend(omnibar_actions.into_iter().map(TopBarAction::Omnibar));

                        // Zone 3 (Right): [Layers (N)] · [Inspector] | [⚙] · [?]
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 5.0;

                            if icon_button(
                                ui,
                                IconKind::Help,
                                inputs.help_open,
                                "Quick-Start & Keyboard Shortcuts (F1)",
                            )
                            .clicked()
                            {
                                actions.push(TopBarAction::ToggleQuickHelp);
                            }

                            if icon_button(
                                ui,
                                IconKind::Settings,
                                inputs.settings_open,
                                "Settings (Basemaps, Cache & GPU, STAC / Cloud)",
                            )
                            .clicked()
                            {
                                actions.push(TopBarAction::ToggleSettings);
                            }

                            ui.separator();

                            if show_panel_toggle_chip(
                                ui,
                                IconKind::Inspector,
                                "Inspector",
                                inputs.inspector_open,
                                "Toggle Inspector (Analytics & Attribute Table) [I]",
                            )
                            .clicked()
                            {
                                actions.push(TopBarAction::ToggleInspectorPanel);
                            }

                            let layers_label = if inputs.visible_source_count > 0 {
                                format!("Layers ({})", inputs.visible_source_count)
                            } else {
                                "Layers".to_owned()
                            };
                            if show_panel_toggle_chip(
                                ui,
                                IconKind::Layers,
                                &layers_label,
                                inputs.layers_open,
                                "Toggle Layers panel [L]",
                            )
                            .clicked()
                            {
                                actions.push(TopBarAction::ToggleLayersPanel);
                            }

                            if inputs.unavailable_layer_count > 0 {
                                let badge = format!("{} missing", inputs.unavailable_layer_count);
                                if ui
                                    .button(
                                        egui::RichText::new(badge).color(WARN_TEXT_COLOR).small(),
                                    )
                                    .on_hover_text(
                                        "Saved workspace layers could not be reopened (preserved in session.json). Click to view.",
                                    )
                                    .clicked()
                                {
                                    actions.push(TopBarAction::ShowUnavailableSessionLayers);
                                }
                            }
                        });
                    });
                })
                .response
                .rect
        });

    (actions, area_resp.inner)
}
