//! Strict non-wrapping 3-zone floating Top Bar (`38 pt` tall, `10 pt` margins,
//! `Order::Background` + `.interactable(true)`):
//! - Left zone: `VeldMap` | `File ▾`
//! - Center zone: `Omnibar` + browser-style `☆` Camera Bookmarks button
//! - Right zone: `[N missing]` `[Layers (N)]` · `[Inspector]` | `[⚙]` · `[?]`
//!
//! Strictly action-only (`ui_forbidden`-compliant).

use std::path::PathBuf;

use eframe::egui;

use crate::format;
use crate::format::display_name_from_path;
use crate::storage::session::{CameraBookmark, MAX_BOOKMARKS};

use super::icons::{IconKind, paint_icon};
use super::omnibar::{OmnibarAction, OmnibarInputs, OmnibarUiState, show_omnibar};
use super::shell::{SHELL_MARGIN_PT, TOP_BAR_HEIGHT_PT};
use super::theme;
use super::widgets::{compact_button, icon_button, section_header, submitted_with_enter};
use super::{WARN_TEXT_COLOR, WorkspaceCommand};

const BOOKMARKS_POPOVER_WIDTH_PT: f32 = 280.0;
const BOOKMARK_BTN_WIDTH_PT: f32 = 26.0;

/// User intent emitted by the floating Top Bar and applied by `VeldmapApp`.
#[derive(Clone, Debug)]
pub(crate) enum TopBarAction {
    NewWorkspace,
    Workspace(WorkspaceCommand),
    OpenTimelineFolderDialog,
    OpenPathPrompt,
    OpenRecentFile(PathBuf),
    ClearRecentFiles,
    SaveProjectDialog,
    OpenProjectDialog,
    OpenExportPngModal,
    Quit,
    ToggleLayersPanel,
    ToggleInspectorPanel,
    ToggleSettings,
    ToggleQuickHelp,
    ShowUnavailableSessionLayers,
    SaveBookmark(String),
    GoToBookmark(CameraBookmark),
    DeleteBookmark(usize),
    Omnibar(OmnibarAction),
}

/// Read-only inputs rendered by [`show_top_bar`].
#[derive(Clone, Copy)]
pub(crate) struct TopBarInputs<'a> {
    pub(crate) adapter_label: &'a str,
    pub(crate) visible_source_count: usize,
    pub(crate) total_source_count: usize,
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

/// Format the Top Bar `Layers` toggle badge so hiding all layers never makes
/// a loaded workspace look empty:
/// - `0` loaded → `"Layers"`
/// - all `N` visible → `"Layers (N)"`
/// - `V` of `N` visible → `"Layers (V/N)"`
pub(crate) fn format_layers_badge(visible: usize, total: usize) -> String {
    if total == 0 {
        "Layers".to_owned()
    } else if visible >= total {
        format!("Layers ({total})")
    } else {
        format!("Layers ({visible}/{total})")
    }
}

/// Transient UI state for the floating Top Bar (Omnibar + Bookmark name input).
#[derive(Clone, Debug, Default)]
pub(crate) struct TopBarState {
    pub(crate) omnibar: OmnibarUiState,
    bookmark_name: String,
    #[cfg(test)]
    pub(crate) last_omnibar_rect: Option<egui::Rect>,
    #[cfg(test)]
    pub(crate) last_bookmarks_popup_rect: Option<egui::Rect>,
}

#[cfg(test)]
impl TopBarState {
    pub(crate) fn set_bookmark_name_for_test(&mut self, name: impl Into<String>) {
        self.bookmark_name = name.into();
    }
}

fn show_file_menu(ui: &mut egui::Ui, inputs: TopBarInputs<'_>, actions: &mut Vec<TopBarAction>) {
    ui.menu_button("File ▾", |ui| {
        if ui
            .button("New Workspace")
            .on_hover_text("Clear all layers, boundaries, compare mode, and reset view")
            .clicked()
        {
            actions.push(TopBarAction::NewWorkspace);
            ui.close();
        }
        ui.separator();
        if ui
            .add(egui::Button::new("Open Local File(s)…").shortcut_text("Ctrl+O"))
            .on_hover_text(
                "Open local GeoTIFF / world-file PNG or JPEG / GeoJSON / Shapefile / GeoPackage / .veldmap.json (Ctrl+O)",
            )
            .clicked()
        {
            actions.push(TopBarAction::Workspace(WorkspaceCommand::OpenFileDialog));
            ui.close();
        }
        if ui
            .button("Open Dated Folder…")
            .on_hover_text("Open a local folder of dated rasters as a multi-epoch Timeline")
            .clicked()
        {
            actions.push(TopBarAction::OpenTimelineFolderDialog);
            ui.close();
        }
        if ui
            .button("Open URL or Path…")
            .on_hover_text("Type or paste a local file path or direct HTTPS COG URL")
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
            .add(egui::Button::new("Save Project (.veldmap.json)…").shortcut_text("Ctrl+S"))
            .on_hover_text(
                "Save layers, sanitized cloud COGs, Band Math recipes, swipe & camera pose (Ctrl+S)",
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
        ui.separator();
        if ui
            .add(egui::Button::new("Quit").shortcut_text("Ctrl+Q"))
            .on_hover_text("Quit VeldMap (Ctrl+Q)")
            .clicked()
        {
            actions.push(TopBarAction::Quit);
            ui.close();
        }
    });
}

fn show_bookmarks_button_and_popover(
    ui: &mut egui::Ui,
    viewport_rect: egui::Rect,
    bookmarks: &[CameraBookmark],
    state: &mut TopBarState,
    actions: &mut Vec<TopBarAction>,
) -> egui::Rect {
    let popup_id = egui::Id::unique("omnibar_camera_bookmarks_popover");
    let is_open = egui::Popup::is_id_open(ui.ctx(), popup_id);
    let has_saved = !bookmarks.is_empty();
    let star_color = if is_open || has_saved {
        theme::ACCENT_HOVER
    } else {
        theme::TEXT_MUTED
    };
    let star_glyph = if has_saved { "★" } else { "☆" };
    let tip = if bookmarks.is_empty() {
        "Camera Bookmarks — save current view"
    } else {
        "Camera Bookmarks — save current view or jump to saved views"
    };
    let btn_resp = ui
        .add(
            egui::Button::new(egui::RichText::new(star_glyph).color(star_color))
                .fill(if is_open {
                    theme::ACCENT_FILL_SUBTLE
                } else {
                    theme::INPUT_WELL_BG
                })
                .stroke(egui::Stroke::new(
                    1.0,
                    if is_open {
                        theme::ACTIVE_BORDER
                    } else {
                        theme::HAIRLINE_BORDER_STRONG
                    },
                ))
                .corner_radius(theme::RADIUS_CONTROL)
                .min_size(egui::vec2(BOOKMARK_BTN_WIDTH_PT, 22.0)),
        )
        .on_hover_text(tip);
    if btn_resp.clicked() {
        state.omnibar.close_popup();
        egui::Popup::toggle_id(ui.ctx(), popup_id);
    }

    let right_x = btn_resp
        .rect
        .right()
        .min(viewport_rect.right() - SHELL_MARGIN_PT);
    let popup_w = BOOKMARKS_POPOVER_WIDTH_PT.min((viewport_rect.width() - 20.0).max(180.0));
    let inner_w = (popup_w - 22.0).max(158.0);
    let anchor_pos = egui::pos2(right_x, btn_resp.rect.bottom() + 6.0);

    let popup_resp = egui::Popup::new(
        popup_id,
        ui.ctx().clone(),
        egui::PopupAnchor::Position(anchor_pos),
        btn_resp.layer_id,
    )
    .open_memory(None)
    .align(egui::RectAlign::BOTTOM_END)
    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
    .frame(
        egui::Frame::NONE
            .fill(theme::POPUP_MENU_BG)
            .stroke(egui::Stroke::new(1.0, theme::HAIRLINE_BORDER_STRONG))
            .corner_radius(theme::RADIUS_CARD)
            .inner_margin(egui::Margin::same(10)),
    )
    .width(popup_w)
    .show(|ui| {
        ui.set_width(inner_w);
        ui.set_max_width(inner_w);
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);

        section_header(ui, "CAMERA BOOKMARKS");
        ui.separator();

        let at_cap = bookmarks.len() >= MAX_BOOKMARKS;
        let input_w = (inner_w - 58.0).clamp(110.0, 200.0);
        ui.horizontal(|ui| {
            let bm_resp = ui.add(
                egui::TextEdit::singleline(&mut state.bookmark_name)
                    .id_salt("top_bar_bookmark_name_input")
                    .desired_width(input_w)
                    .clip_text(true)
                    .hint_text("Save current view…"),
            );
            let enter = submitted_with_enter(ui, &bm_resp);
            let save_clicked = ui
                .add_enabled(!at_cap, egui::Button::new("Save").small())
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

        ui.add_space(4.0);
        if bookmarks.is_empty() {
            ui.label(
                egui::RichText::new("No saved camera bookmarks")
                    .small()
                    .color(theme::TEXT_MUTED),
            );
        } else {
            let mut close_now = false;
            let row_w = (inner_w - 30.0).max(100.0);
            for (idx, bm) in bookmarks.iter().enumerate() {
                ui.horizontal(|ui| {
                    let tip = format!(
                        "{}\n{} · Alt {} · Hdg {:.1}°",
                        bm.name,
                        format::format_lat_lon(bm.pose.lat_deg, bm.pose.lon_deg),
                        format::format_distance_m(bm.pose.height_m),
                        bm.pose.heading_deg
                    );
                    let row_btn = ui
                        .allocate_ui_with_layout(
                            egui::vec2(row_w, 22.0),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.set_min_size(egui::vec2(row_w, 22.0));
                                ui.set_max_size(egui::vec2(row_w, 22.0));
                                ui.add_sized(
                                    [row_w, 22.0],
                                    egui::Button::new(egui::RichText::new(&bm.name).small())
                                        .truncate(),
                                )
                                .on_hover_text(tip)
                            },
                        )
                        .inner;
                    if row_btn.clicked() {
                        actions.push(TopBarAction::GoToBookmark(bm.clone()));
                        close_now = true;
                    }
                    if compact_button(ui, "×")
                        .on_hover_text("Delete bookmark")
                        .clicked()
                    {
                        actions.push(TopBarAction::DeleteBookmark(idx));
                    }
                });
            }
            if close_now {
                ui.close();
            }
        }
    });

    #[cfg(test)]
    {
        state.last_bookmarks_popup_rect = popup_resp.map(|r| r.response.rect);
    }
    #[cfg(not(test))]
    let _ = popup_resp;

    btn_resp.rect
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

                    // Compute balanced Omnibar + ☆ Bookmarks width (up to 400 pt
                    // on viewports >= 1200 pt so placeholder never clips, smoothly
                    // yielding below 360 pt at 900–1024 px and when the Missing
                    // badge is visible so Zone 3 never overlaps Omnibar/☆).
                    let max_omnibar_w = if viewport_rect.width() >= 1200.0 {
                        400.0
                    } else {
                        360.0
                    };
                    let bookmark_extra_w = BOOKMARK_BTN_WIDTH_PT + 6.0;
                    let reserved_sides = if inputs.unavailable_layer_count > 0 {
                        546.0 + bookmark_extra_w
                    } else {
                        466.0 + bookmark_extra_w
                    };
                    let target_omnibar_w = (inner_w - reserved_sides).clamp(140.0, max_omnibar_w);
                    let target_center_w = target_omnibar_w + bookmark_extra_w;

                    let bar_inner_rect = ui.max_rect();
                    ui.horizontal_centered(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;

                        // Zone 1 (Left): VeldMap | File ▾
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
                        let left_end_x = ui.cursor().left();

                        // Estimate right zone width so Center Omnibar + ☆ sits centered
                        // in the bar while never colliding with Left or Right zones.
                        let right_est_w = if inputs.unavailable_layer_count > 0 {
                            384.0
                        } else {
                            304.0
                        };
                        let right_zone_left =
                            (bar_inner_rect.right() - right_est_w).max(left_end_x + 8.0);
                        let desired_center_left = bar_inner_rect.center().x - target_center_w * 0.5;
                        let omnibar_left = desired_center_left
                            .max(left_end_x + 8.0)
                            .min((right_zone_left - target_center_w - 8.0).max(left_end_x + 8.0));
                        let lead_gap = (omnibar_left - left_end_x).max(0.0);
                        if lead_gap > 0.5 {
                            ui.add_space(lead_gap);
                        }

                        // Zone 2 (Center): Omnibar (Enter submits, NO Go button) + ☆ Bookmarks
                        let fitted_omnibar_w =
                            (right_zone_left - ui.cursor().left() - bookmark_extra_w - 8.0)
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
                        let bookmark_rect = show_bookmarks_button_and_popover(
                            ui,
                            viewport_rect,
                            inputs.bookmarks,
                            state,
                            &mut actions,
                        );
                        #[cfg(test)]
                        {
                            state.last_omnibar_rect = Some(omnibar_rect.union(bookmark_rect));
                        }
                        #[cfg(not(test))]
                        let _ = (omnibar_rect, bookmark_rect);
                        actions.extend(omnibar_actions.into_iter().map(TopBarAction::Omnibar));

                        // Zone 3 (Right): [N missing] [Layers (N)] · [Inspector] | [⚙] · [?]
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

                            let layers_label = format_layers_badge(
                                inputs.visible_source_count,
                                inputs.total_source_count,
                            );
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
