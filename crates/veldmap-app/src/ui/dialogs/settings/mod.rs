//! Fixed-height, top-anchored centered 4-tab Settings modal:
//! 1. `General & Network`
//! 2. `Basemaps & Tiles`
//! 3. `STAC Catalogs`
//! 4. `Performance & Cache`
//!
//! Strictly action-only: emits [`SettingsAction`] values back to `VeldmapApp`
//! without mutating storage, managers, GPU caches, or calling OS file dialogs.

mod basemap_tab;
mod cache_tab;
mod general_tab;
mod stac_tab;

use eframe::egui;

use crate::storage::DiskCacheStatus;
use crate::storage::settings::{AppSettings, AppSettingsDraft, BasemapSelection, XyzProfile};
use crate::ui::widgets::primary_button;
use crate::ui::{ERROR_TEXT_COLOR, theme};

use basemap_tab::show_basemap_tab;
use cache_tab::show_cache_tab;
use general_tab::show_general_tab;
use stac_tab::show_stac_tab;

const SETTINGS_WINDOW_WIDTH_PT: f32 = 560.0;
const SETTINGS_BODY_HEIGHT_PT: f32 = 348.0;

/// Action emitted by the shared named-profile selector bar in Settings tabs.
pub(super) enum ProfileBarAction {
    None,
    Add,
    Delete,
}

/// Render the shared `Profile: [ComboBox] [+ Add] [Delete]` toolbar used by
/// the Basemaps & Tiles and STAC Catalogs Settings tabs.
pub(super) fn show_profile_selector_bar<T>(
    ui: &mut egui::Ui,
    combo_id: &str,
    profiles: &[T],
    active_profile: &mut usize,
    name_of: fn(&T) -> &str,
    add_hover: &str,
    delete_hover: &str,
) -> ProfileBarAction {
    let mut action = ProfileBarAction::None;
    ui.horizontal(|ui| {
        ui.label("Profile:");
        if profiles.is_empty() {
            ui.weak("None configured");
        } else {
            let active_idx = (*active_profile).min(profiles.len() - 1);
            *active_profile = active_idx;
            let selected_label = name_of(&profiles[active_idx]);
            egui::ComboBox::from_id_salt(combo_id)
                .selected_text(selected_label)
                .width(190.0)
                .show_ui(ui, |ui| {
                    for (idx, p) in profiles.iter().enumerate() {
                        ui.selectable_value(active_profile, idx, name_of(p));
                    }
                });
        }
        if ui.small_button("+ Add").on_hover_text(add_hover).clicked() {
            action = ProfileBarAction::Add;
        }
        if !profiles.is_empty()
            && ui
                .small_button("Delete")
                .on_hover_text(delete_hover)
                .clicked()
        {
            action = ProfileBarAction::Delete;
        }
    });
    action
}

/// Active tab inside the unified 4-tab Settings modal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum SettingsTab {
    #[default]
    GeneralNetwork,
    BasemapsTiles,
    StacCatalogs,
    PerformanceCache,
}

/// User intent emitted by the Settings modal and applied by `VeldmapApp`.
#[derive(Clone, Debug)]
pub(crate) enum SettingsAction {
    /// Commit edited settings from the Settings window.
    ///
    /// When `apply_basemap_selection` is `true`, persists `draft.active_basemap`
    /// and clears any ephemeral workspace basemap override; when `false`,
    /// preserves the active basemap and workspace override while saving other fields.
    ApplyDraft {
        draft: Box<AppSettingsDraft>,
        apply_basemap_selection: bool,
        close_after_save: bool,
    },
    /// Save the current draft (preserving the active basemap and any workspace
    /// override) and add the active Custom Tile Layer (XYZ) profile as a
    /// transparent Map Overlay.
    AddActiveXyzAsOverlay(Box<AppSettingsDraft>),
    /// Open a native OS file picker (handled in `DialogHost`) to choose a local
    /// `.ttf` / `.otf` / `.ttc` fallback font file.
    BrowseFallbackFont,
    /// Request an asynchronous SQLite disk cache clear off the UI thread.
    ClearDiskCache,
}

/// Transient UI editing state for the unified Settings modal.
#[derive(Clone, Debug)]
pub(crate) struct SettingsWindowState {
    open: bool,
    active_tab: SettingsTab,
    draft: AppSettingsDraft,
    /// `true` when the user explicitly chose a basemap for this draft
    /// (e.g. via `Configure Custom Tile Layer...` or the Default Basemap combo)
    /// so clicking `Save & Close` clears any active workspace basemap override
    /// even if the selection matches persisted `settings.active_basemap`.
    basemap_selected: bool,
    /// Validation / load error for `fallback_font_path`, populated outside `ui/`.
    fallback_font_error: Option<String>,
    /// Inline confirmation step before clearing the SQLite disk cache.
    confirm_clear_cache: bool,
}

impl SettingsWindowState {
    pub(crate) fn new(initial: &AppSettings) -> Self {
        Self {
            open: false,
            active_tab: SettingsTab::GeneralNetwork,
            draft: AppSettingsDraft::from_settings(initial),
            basemap_selected: false,
            fallback_font_error: None,
            confirm_clear_cache: false,
        }
    }

    /// Update the user-facing fallback font load/validation error shown in the
    /// Settings modal (`None` when unloaded or loaded cleanly).
    pub(crate) fn set_fallback_font_error(&mut self, error: Option<String>) {
        self.fallback_font_error = error;
    }

    /// Populate the draft fallback font path from a native file picker result.
    pub(crate) fn set_draft_fallback_font_path(&mut self, path: String) {
        self.draft.fallback_font_path = path;
        self.fallback_font_error = None;
    }

    /// Whether the Settings modal is currently open.
    pub(crate) fn is_open(&self) -> bool {
        self.open
    }

    /// Currently selected Settings tab.
    pub(crate) fn active_tab(&self) -> SettingsTab {
        self.active_tab
    }

    /// Open the Settings modal focused on `tab`, synchronizing the draft from
    /// persisted `settings` if the modal was previously closed.
    pub(crate) fn open_tab(&mut self, settings: &AppSettings, tab: SettingsTab) {
        if !self.open {
            self.sync_from_settings(settings);
            self.open = true;
        }
        self.active_tab = tab;
        self.confirm_clear_cache = false;
    }

    /// Close the Settings modal.
    pub(crate) fn close(&mut self) {
        self.open = false;
        self.confirm_clear_cache = false;
    }

    /// Mirror an already-applied `active_basemap` into the draft (preserving
    /// unsaved edits in an open Settings window without staging a new basemap
    /// override-clear).
    pub(crate) fn set_draft_active_basemap(&mut self, selection: BasemapSelection) {
        self.draft.active_basemap = selection;
        self.basemap_selected = false;
        if selection == BasemapSelection::CustomXyz && self.draft.xyz.profiles.is_empty() {
            self.draft.xyz.add_profile();
        }
    }

    /// Stage an explicit user basemap choice in the Settings draft so clicking
    /// `Save & Close` commits it and clears any ephemeral workspace basemap
    /// override.
    pub(crate) fn stage_basemap_selection(&mut self, selection: BasemapSelection) {
        self.set_draft_active_basemap(selection);
        self.basemap_selected = true;
    }

    /// Update only the draft's `offline_mode` toggle (preserving unsaved edits
    /// in an open Settings window).
    pub(crate) fn set_draft_offline_mode(&mut self, offline: bool) {
        self.draft.offline_mode = offline;
    }

    #[cfg(test)]
    pub(crate) fn draft_offline_mode(&self) -> bool {
        self.draft.offline_mode
    }

    /// Synchronize the Settings draft from persisted [`AppSettings`].
    pub(crate) fn sync_from_settings(&mut self, settings: &AppSettings) {
        self.draft = AppSettingsDraft::from_settings(settings);
        self.basemap_selected = false;
        self.confirm_clear_cache = false;
    }

    /// Validate all configured Custom Tile Layer (XYZ) profiles and (when
    /// `CustomXyz` is selected as basemap) require the active profile to be
    /// configured.
    fn custom_validation(&self) -> Result<(), String> {
        if let Some(err) = self.draft.xyz.validation_error() {
            return Err(err);
        }
        if self.draft.active_basemap == BasemapSelection::CustomXyz
            && !self
                .draft
                .xyz
                .active_profile()
                .is_some_and(XyzProfile::is_configured)
        {
            return Err("URL template must not be empty".to_owned());
        }
        Ok(())
    }
}

/// Render the fixed-height, top-anchored centered Settings modal when open,
/// returning any user actions to apply in `VeldmapApp`.
pub(crate) fn show_settings_window(
    ctx: &egui::Context,
    settings: &AppSettings,
    disk_status: &DiskCacheStatus,
    offline_locked: bool,
    state: &mut SettingsWindowState,
) -> Vec<SettingsAction> {
    if !state.open {
        return Vec::new();
    }

    let screen = ctx.content_rect();
    let win_w = SETTINGS_WINDOW_WIDTH_PT.min((screen.width() - 32.0).max(360.0));
    let body_h = (screen.height() - 200.0).clamp(220.0, SETTINGS_BODY_HEIGHT_PT);
    let est_total_h = body_h + 116.0;
    let top_y = ((screen.height() - est_total_h) * 0.42).clamp(56.0, 128.0);

    let mut actions = Vec::new();
    let mut cancel_clicked = false;
    let scrim = theme::modal_backdrop_scrim(ctx, "settings");
    if scrim.clicked || theme::modal_escape_pressed(ctx) {
        cancel_clicked = true;
    }

    let resp = egui::Window::new("Settings")
        .id(egui::Id::unique("veldmap_settings_modal"))
        .order(egui::Order::Middle)
        .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, top_y))
        .title_bar(false)
        .collapsible(false)
        .resizable(false)
        .fixed_size(egui::vec2(win_w, est_total_h))
        .frame(theme::modal_card_frame())
        .show(ctx, |ui| {
            ui.set_width(win_w);
            if theme::show_modal_header(ui, "Settings", "Close Settings (Esc)", true) {
                cancel_clicked = true;
            }
            ui.add_space(4.0);

            let prev_tab = state.active_tab;
            ui.horizontal(|ui| {
                ui.selectable_value(
                    &mut state.active_tab,
                    SettingsTab::GeneralNetwork,
                    "General & Network",
                );
                ui.selectable_value(
                    &mut state.active_tab,
                    SettingsTab::BasemapsTiles,
                    "Basemaps & Tiles",
                );
                ui.selectable_value(
                    &mut state.active_tab,
                    SettingsTab::StacCatalogs,
                    "STAC Catalogs",
                );
                ui.selectable_value(
                    &mut state.active_tab,
                    SettingsTab::PerformanceCache,
                    "Performance & Cache",
                );
            });
            if state.active_tab != prev_tab {
                state.confirm_clear_cache = false;
            }
            ui.separator();

            let mut basemap_valid = state.custom_validation().is_ok();
            let mut stac_valid = state.draft.stac.validation_error().is_none();
            let mut geocoder_valid = state.draft.geocoder.validation_error().is_none();

            egui::ScrollArea::vertical()
                .id_salt(("settings_tab_body_scroll", state.active_tab))
                .max_height(body_h)
                .min_scrolled_height(body_h)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.set_min_height(body_h);
                    match state.active_tab {
                        SettingsTab::GeneralNetwork => {
                            geocoder_valid = show_general_tab(
                                ui,
                                offline_locked,
                                &mut state.draft.offline_mode,
                                &mut state.draft.geocoder,
                                &mut state.draft.fallback_font_path,
                                state.fallback_font_error.as_deref(),
                                &mut actions,
                            );
                        }
                        SettingsTab::BasemapsTiles => {
                            let v = show_basemap_tab(
                                ui,
                                settings,
                                stac_valid && geocoder_valid,
                                state,
                                &mut actions,
                            );
                            basemap_valid = v.custom_valid;
                        }
                        SettingsTab::StacCatalogs => {
                            stac_valid = show_stac_tab(ui, &mut state.draft.stac);
                        }
                        SettingsTab::PerformanceCache => {
                            show_cache_tab(
                                ui,
                                disk_status,
                                &mut state.draft.disk_cache_max_mb,
                                &mut state.draft.gpu_tile_cache_max_mb,
                                &mut state.confirm_clear_cache,
                                &mut actions,
                            );
                        }
                    }
                });

            let can_apply = basemap_valid && stac_valid && geocoder_valid;

            ui.separator();
            egui::Sides::new().shrink_left().show(
                ui,
                |ui| {
                    if !geocoder_valid && state.active_tab != SettingsTab::GeneralNetwork {
                        ui.colored_label(
                            ERROR_TEXT_COLOR,
                            egui::RichText::new("Fix invalid General & Network settings.").small(),
                        );
                    } else if !basemap_valid && state.active_tab != SettingsTab::BasemapsTiles {
                        ui.colored_label(
                            ERROR_TEXT_COLOR,
                            egui::RichText::new("Fix invalid Basemaps & Tiles settings.").small(),
                        );
                    } else if !stac_valid && state.active_tab != SettingsTab::StacCatalogs {
                        ui.colored_label(
                            ERROR_TEXT_COLOR,
                            egui::RichText::new("Fix invalid STAC Catalogs settings.").small(),
                        );
                    }
                },
                |ui| {
                    if ui
                        .add_enabled_ui(can_apply, |ui| primary_button(ui, "Save & Close"))
                        .inner
                        .clicked()
                    {
                        actions.push(SettingsAction::ApplyDraft {
                            draft: Box::new(state.draft.clone()),
                            apply_basemap_selection: state.basemap_selected,
                            close_after_save: true,
                        });
                    }
                    if ui.button("Cancel").clicked() {
                        cancel_clicked = true;
                    }
                },
            );
        });
    if let Some(ref r) = resp {
        theme::raise_modal_layer(ctx, scrim.layer_id, r.response.layer_id);
    }

    if cancel_clicked {
        state.sync_from_settings(settings);
        state.open = false;
    }
    actions
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::test_harness::{HeadlessUiHarness, output_contains_text};

    #[test]
    fn custom_validation_checks_profiles_and_active_custom_basemap() {
        let mut settings = AppSettings::default();
        settings.active_basemap = BasemapSelection::CustomXyz;
        let mut state = SettingsWindowState::new(&settings);

        assert!(state.custom_validation().is_err());
        state.draft.xyz.add_profile();
        state.draft.xyz.ensure_active_profile_mut().url_template =
            "https://tiles.example.org/{z}/{x}/{y}.png".to_owned();
        assert!(state.custom_validation().is_ok());
    }

    #[test]
    fn use_custom_tile_layer_and_save_and_close_emit_expected_apply_draft_flags() {
        let mut settings = AppSettings::default();
        settings.active_basemap = BasemapSelection::CustomXyz;
        settings.xyz.add_profile();
        settings.xyz.ensure_active_profile_mut().url_template =
            "https://tiles.example.org/{z}/{x}/{y}.png".to_owned();
        let disk_status = DiskCacheStatus::default();
        let mut state = SettingsWindowState::new(&settings);
        state.open_tab(&settings, SettingsTab::BasemapsTiles);

        let mut harness = HeadlessUiHarness::desktop();
        let emitted = harness.click_text("Use Custom Tile Layer", |ui| {
            show_settings_window(ui.ctx(), &settings, &disk_status, false, &mut state)
                .into_iter()
                .find(|a| matches!(a, SettingsAction::ApplyDraft { .. }))
        });
        assert!(
            matches!(
                emitted,
                Some(SettingsAction::ApplyDraft {
                    draft,
                    apply_basemap_selection: true,
                    close_after_save: false,
                }) if draft.active_basemap == BasemapSelection::CustomXyz
            ),
            "clicking 'Use Custom Tile Layer' must emit ApplyDraft with apply_basemap_selection=true"
        );

        let normal_apply = harness.click_text("Save & Close", |ui| {
            show_settings_window(ui.ctx(), &settings, &disk_status, false, &mut state)
                .into_iter()
                .find(|a| matches!(a, SettingsAction::ApplyDraft { .. }))
        });
        assert!(
            matches!(
                normal_apply,
                Some(SettingsAction::ApplyDraft {
                    apply_basemap_selection: false,
                    close_after_save: true,
                    ..
                })
            ),
            "normal Save & Close must emit apply_basemap_selection=false, close_after_save=true"
        );

        state.stage_basemap_selection(BasemapSelection::CustomXyz);
        let staged_apply = harness.click_text("Save & Close", |ui| {
            show_settings_window(ui.ctx(), &settings, &disk_status, false, &mut state)
                .into_iter()
                .find(|a| matches!(a, SettingsAction::ApplyDraft { .. }))
        });
        assert!(
            matches!(
                staged_apply,
                Some(SettingsAction::ApplyDraft {
                    draft,
                    apply_basemap_selection: true,
                    close_after_save: true,
                }) if draft.active_basemap == BasemapSelection::CustomXyz
            ),
            "staged Save & Close must emit apply_basemap_selection=true"
        );

        state.set_draft_active_basemap(BasemapSelection::CustomXyz);
        let mirrored_apply = harness.click_text("Save & Close", |ui| {
            show_settings_window(ui.ctx(), &settings, &disk_status, false, &mut state)
                .into_iter()
                .find(|a| matches!(a, SettingsAction::ApplyDraft { .. }))
        });
        assert!(
            matches!(
                mirrored_apply,
                Some(SettingsAction::ApplyDraft {
                    apply_basemap_selection: false,
                    ..
                })
            ),
            "set_draft_active_basemap must clear basemap_selected"
        );
    }

    #[test]
    fn settings_four_tabs_keep_fixed_height_browse_font_and_confirm_clear_cache() {
        let settings = AppSettings::default();
        let disk_status = DiskCacheStatus {
            available: true,
            ..DiskCacheStatus::default()
        };
        let mut state = SettingsWindowState::new(&settings);
        state.open_tab(&settings, SettingsTab::GeneralNetwork);
        let mut harness = HeadlessUiHarness::desktop();

        // Browse… in General & Network emits SettingsAction::BrowseFallbackFont.
        let browse = harness.click_text("Browse…", |ui| {
            show_settings_window(ui.ctx(), &settings, &disk_status, false, &mut state)
                .into_iter()
                .find(|a| matches!(a, SettingsAction::BrowseFallbackFont))
        });
        assert!(matches!(browse, Some(SettingsAction::BrowseFallbackFont)));

        // Switching to Performance & Cache requires confirmation before ClearDiskCache.
        state.open_tab(&settings, SettingsTab::PerformanceCache);
        let first_click = harness.click_text("Clear Disk Cache…", |ui| {
            show_settings_window(ui.ctx(), &settings, &disk_status, false, &mut state)
                .into_iter()
                .find(|a| matches!(a, SettingsAction::ClearDiskCache))
        });
        assert!(
            first_click.is_none(),
            "first Clear Disk Cache click must ask for confirmation"
        );
        let confirm_frame = harness.run_two_frames(|ui| {
            show_settings_window(ui.ctx(), &settings, &disk_status, false, &mut state)
        });
        assert!(output_contains_text(
            &confirm_frame.output.shapes,
            "Confirm Clear"
        ));
        let confirmed = harness.click_text("Confirm Clear", |ui| {
            show_settings_window(ui.ctx(), &settings, &disk_status, false, &mut state)
                .into_iter()
                .find(|a| matches!(a, SettingsAction::ClearDiskCache))
        });
        assert!(matches!(confirmed, Some(SettingsAction::ClearDiskCache)));

        // Cancel discards unsaved edits and closes modal.
        state.draft.offline_mode = true;
        let _ = harness.click_text("Cancel", |ui| {
            let _ = show_settings_window(ui.ctx(), &settings, &disk_status, false, &mut state);
            Option::<()>::None
        });
        assert!(!state.is_open());
        assert!(!state.draft_offline_mode());
    }

    #[test]
    fn settings_header_close_aligns_flush_right_with_footer_across_all_tabs() {
        let settings = AppSettings::default();
        let disk_status = DiskCacheStatus::default();
        let mut state = SettingsWindowState::new(&settings);
        let mut harness = HeadlessUiHarness::desktop();

        for tab in [
            SettingsTab::GeneralNetwork,
            SettingsTab::BasemapsTiles,
            SettingsTab::StacCatalogs,
            SettingsTab::PerformanceCache,
        ] {
            state.open_tab(&settings, tab);
            let settled = harness.run_two_frames(|ui| {
                show_settings_window(ui.ctx(), &settings, &disk_status, false, &mut state)
            });

            let title_rect =
                crate::ui::test_harness::find_text_rect(&settled.output.shapes, "Settings")
                    .expect("Settings title must render");
            let save_rect =
                crate::ui::test_harness::find_text_rect(&settled.output.shapes, "Save & Close")
                    .expect("Save & Close button must render");
            let last_tab_rect = crate::ui::test_harness::find_text_rect(
                &settled.output.shapes,
                "Performance & Cache",
            )
            .expect("4th tab must render");

            // The 4-tab row must fit comfortably within the modal width without
            // pushing the footer wider than the header.
            assert!(
                last_tab_rect.right() <= save_rect.right() + 12.0,
                "tab {tab:?}: 4-tab bar right ({:.1}) exceeded footer right ({:.1})",
                last_tab_rect.right(),
                save_rect.right()
            );

            // Locate the rightmost painted stroke/rect in the header band (the `x` close button).
            let mut close_max_x = f32::NEG_INFINITY;
            fn visit_header_bounds(shape: &egui::Shape, y_min: f32, y_max: f32, out: &mut f32) {
                match shape {
                    egui::Shape::Vec(children) => {
                        for child in children {
                            visit_header_bounds(child, y_min, y_max, out);
                        }
                    }
                    egui::Shape::LineSegment { points, .. } => {
                        for p in points {
                            if p.y >= y_min && p.y <= y_max {
                                *out = out.max(p.x);
                            }
                        }
                    }
                    _ => {}
                }
            }
            for clipped in &settled.output.shapes {
                visit_header_bounds(
                    &clipped.shape,
                    title_rect.top() - 8.0,
                    title_rect.bottom() + 8.0,
                    &mut close_max_x,
                );
            }
            assert!(
                close_max_x.is_finite(),
                "tab {tab:?}: close icon strokes must render in header row"
            );
            // `Save & Close` text sits ~8 pt inside the button's right border, and
            // the `x` glyph sits ~6 pt inside its 22 pt button; their right edges
            // should align within a few points (not ~55 pt inset).
            let delta = (save_rect.right() - close_max_x).abs();
            assert!(
                delta <= 16.0,
                "tab {tab:?}: header close icon ({close_max_x:.1}) misaligned from footer Save & Close ({:.1}), delta={delta:.1}",
                save_rect.right()
            );
        }
    }

    #[test]
    fn settings_combobox_reopen_clicks_overlapping_option_and_backdrop_dims_sibling_window() {
        let settings = AppSettings::default();
        let disk_status = DiskCacheStatus::default();
        let mut state = SettingsWindowState::new(&settings);
        let mut harness = HeadlessUiHarness::desktop();
        let mut sibling_clicked = false;
        let mut modal_rect = egui::Rect::NOTHING;

        let render_scene = |ui: &mut egui::Ui,
                            state: &mut SettingsWindowState,
                            sibling_clicked: &mut bool,
                            modal_rect: &mut egui::Rect| {
            // Sibling floating `Order::Middle` window positioned outside the
            // centered Settings card (like Point Readout / Band Math Builder).
            egui::Window::new("Sibling Floating Card")
                .id(egui::Id::unique("test_sibling_middle_window"))
                .order(egui::Order::Middle)
                .fixed_pos(egui::pos2(36.0, 90.0))
                .show(ui.ctx(), |ui| {
                    if ui.button("Sibling Target").clicked() {
                        *sibling_clicked = true;
                    }
                });

            let _ = show_settings_window(ui.ctx(), &settings, &disk_status, false, state);
            if state.is_open() {
                let id = egui::Id::unique("veldmap_settings_modal");
                if let Some(rect) = ui.ctx().memory(|m| m.area_rect(id)) {
                    *modal_rect = rect;
                }
            }
        };

        // Frame warmup: open sibling window first so it already exists in `Order::Middle`.
        let _ = harness.run_two_frames(|ui| {
            render_scene(ui, &mut state, &mut sibling_clicked, &mut modal_rect);
        });

        // 1. Open Settings on Basemaps & Tiles.
        state.open_tab(&settings, SettingsTab::BasemapsTiles);
        let settled1 = harness.run_two_frames(|ui| {
            render_scene(ui, &mut state, &mut sibling_clicked, &mut modal_rect);
        });
        assert!(modal_rect.is_positive(), "Settings modal rect must settle");

        // Open Default Basemap ComboBox and click an option overlapping the modal rect.
        let initial_label = settings.active_basemap.label();
        let nasa_label = BasemapSelection::NasaGibsBlueMarble.label();
        let eox_label = BasemapSelection::EoxSentinel2Cloudless.label();

        let combo_rect1 =
            crate::ui::test_harness::find_text_rect(&settled1.output.shapes, initial_label)
                .expect("Default Basemap ComboBox must render");
        let _ = harness.click_at(combo_rect1.center(), |ui| {
            render_scene(ui, &mut state, &mut sibling_clicked, &mut modal_rect);
        });
        let popup1 = harness.run_two_frames(|ui| {
            render_scene(ui, &mut state, &mut sibling_clicked, &mut modal_rect);
        });
        let nasa_rect = crate::ui::test_harness::find_text_rect(&popup1.output.shapes, nasa_label)
            .expect("NASA Relief option must render in open ComboBox popup");
        assert!(
            modal_rect.intersects(nasa_rect),
            "ComboBox option ({nasa_rect:?}) should overlap Settings modal ({modal_rect:?}) to exercise z-order hit-testing"
        );
        let _ = harness.click_at(nasa_rect.center(), |ui| {
            render_scene(ui, &mut state, &mut sibling_clicked, &mut modal_rect);
        });
        assert_eq!(
            state.draft.active_basemap,
            BasemapSelection::NasaGibsBlueMarble,
            "first open ComboBox click must update draft active_basemap"
        );

        // 2. Close Settings via Cancel.
        let _ = harness.click_text("Cancel", |ui| {
            render_scene(ui, &mut state, &mut sibling_clicked, &mut modal_rect);
            Option::<()>::None
        });
        assert!(!state.is_open(), "Cancel must close Settings");

        // 3. Reopen Settings on Basemaps & Tiles (triggers egui#8914 if modal is Order::Foreground!).
        state.open_tab(&settings, SettingsTab::BasemapsTiles);
        let settled2 = harness.run_two_frames(|ui| {
            render_scene(ui, &mut state, &mut sibling_clicked, &mut modal_rect);
        });
        let combo_rect2 =
            crate::ui::test_harness::find_text_rect(&settled2.output.shapes, initial_label)
                .expect("Default Basemap ComboBox must render after reopen");
        let _ = harness.click_at(combo_rect2.center(), |ui| {
            render_scene(ui, &mut state, &mut sibling_clicked, &mut modal_rect);
        });
        let popup2 = harness.run_two_frames(|ui| {
            render_scene(ui, &mut state, &mut sibling_clicked, &mut modal_rect);
        });
        let eox_rect = crate::ui::test_harness::find_text_rect(&popup2.output.shapes, eox_label)
            .expect("EOX option must render in reopened ComboBox popup");
        assert!(
            modal_rect.intersects(eox_rect),
            "reopened ComboBox option ({eox_rect:?}) should overlap Settings modal ({modal_rect:?})"
        );
        let _ = harness.click_at(eox_rect.center(), |ui| {
            render_scene(ui, &mut state, &mut sibling_clicked, &mut modal_rect);
        });
        assert_eq!(
            state.draft.active_basemap,
            BasemapSelection::EoxSentinel2Cloudless,
            "reopened Settings ComboBox click must update draft active_basemap"
        );

        // 4. Clicking over the sibling `Order::Middle` window outside Settings must hit
        //    the raised backdrop scrim (closing Settings and NEVER activating the sibling).
        let after_select = harness.run_two_frames(|ui| {
            render_scene(ui, &mut state, &mut sibling_clicked, &mut modal_rect);
        });
        let sibling_btn_rect =
            crate::ui::test_harness::find_text_rect(&after_select.output.shapes, "Sibling Target")
                .expect("sibling window still painted beneath scrim");
        assert!(
            !modal_rect.intersects(sibling_btn_rect),
            "sibling button must sit outside Settings modal rect"
        );
        let _ = harness.click_at(sibling_btn_rect.center(), |ui| {
            render_scene(ui, &mut state, &mut sibling_clicked, &mut modal_rect);
        });
        assert!(
            !sibling_clicked,
            "raised Order::Middle backdrop scrim must block clicks to sibling Order::Middle windows"
        );
        assert!(
            !state.is_open(),
            "clicking the backdrop scrim outside Settings must cancel and close Settings"
        );
        assert_eq!(
            state.draft.active_basemap, settings.active_basemap,
            "backdrop click cancel must discard unsaved draft changes"
        );
    }
}
