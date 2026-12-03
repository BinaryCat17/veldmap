//! Centered unified 3-tab Settings modal (`Basemap`, `Cache & GPU`, and
//! `STAC / Cloud`).
//!
//! Strictly action-only: emits [`SettingsAction`] values back to `VeldmapApp`
//! without mutating storage, managers, or GPU caches directly.

mod basemap_tab;
mod cache_tab;
mod stac_tab;

use eframe::egui;

use crate::storage::DiskCacheStatus;
use crate::storage::settings::{
    AppSettings, AppSettingsDraft, BasemapSelection, XyzProfile, validate_gibs_date,
};
use crate::ui::widgets::primary_button;
use crate::ui::{ERROR_TEXT_COLOR, theme};

use basemap_tab::show_basemap_tab;
use cache_tab::show_cache_tab;
use stac_tab::show_stac_tab;

/// Action emitted by the shared named-profile selector bar in Settings tabs.
pub(super) enum ProfileBarAction {
    None,
    Add,
    Delete,
}

/// Render the shared `Profile: [ComboBox] [+ Add] [Delete]` toolbar used by
/// the Basemap (Custom Tile Layer XYZ) and STAC / Cloud Settings tabs.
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
                .width(175.0)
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

/// Active tab inside the unified Settings modal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum SettingsTab {
    #[default]
    Basemap,
    CacheGpu,
    StacCloud,
}

/// User intent emitted by the Settings modal and applied by `VeldmapApp`.
#[derive(Clone, Debug)]
pub(crate) enum SettingsAction {
    /// Commit edited basemap, cache/GPU, and STAC settings from the Settings window.
    ///
    /// When `apply_basemap_selection` is `true`, persists `draft.active_basemap`
    /// and clears any ephemeral workspace basemap override; when `false`,
    /// preserves the active basemap and workspace override while saving other fields.
    ApplyDraft {
        draft: Box<AppSettingsDraft>,
        apply_basemap_selection: bool,
    },
    /// Save the current draft (preserving the active basemap and any workspace
    /// override) and add the active Custom Tile Layer (XYZ) profile as a
    /// transparent Map Overlay.
    AddActiveXyzAsOverlay(Box<AppSettingsDraft>),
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
    /// (e.g. via `Configure Custom Tile Layer...`) so clicking `Apply & Save`
    /// clears any active workspace basemap override even if the selection
    /// matches persisted `settings.active_basemap`.
    basemap_selected: bool,
    /// Validation / load error for `fallback_font_path`, populated outside `ui/`.
    fallback_font_error: Option<String>,
}

impl SettingsWindowState {
    pub(crate) fn new(initial: &AppSettings) -> Self {
        Self {
            open: false,
            active_tab: SettingsTab::Basemap,
            draft: AppSettingsDraft::from_settings(initial),
            basemap_selected: false,
            fallback_font_error: None,
        }
    }

    /// Update the user-facing fallback font load/validation error shown in the
    /// Settings modal (`None` when unloaded or loaded cleanly).
    pub(crate) fn set_fallback_font_error(&mut self, error: Option<String>) {
        self.fallback_font_error = error;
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
    }

    /// Close the Settings modal.
    pub(crate) fn close(&mut self) {
        self.open = false;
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
    /// `Apply & Save` commits it and clears any ephemeral workspace basemap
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

    /// Update only the draft's `gibs_date` (preserving unsaved edits in an open
    /// Settings window when the user scrubs `SceneClock` or a dated timeline).
    pub(crate) fn set_draft_gibs_date(&mut self, date: String) {
        self.draft.gibs_date = date;
    }

    #[cfg(test)]
    pub(crate) fn draft_offline_mode(&self) -> bool {
        self.draft.offline_mode
    }

    /// Synchronize the Settings draft from persisted [`AppSettings`].
    pub(crate) fn sync_from_settings(&mut self, settings: &AppSettings) {
        self.draft = AppSettingsDraft::from_settings(settings);
        self.basemap_selected = false;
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

/// Render the centered unified Settings modal when open, returning any user
/// actions to apply in `VeldmapApp`.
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

    let mut actions = Vec::new();
    let mut open = state.open;

    egui::Window::new("Settings")
        .id(egui::Id::unique("veldmap_settings_modal"))
        .order(egui::Order::Middle)
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .default_width(476.0)
        .frame(
            egui::Frame::NONE
                .fill(theme::POPUP_MENU_BG)
                .stroke(egui::Stroke::new(1.0, theme::HAIRLINE_BORDER_STRONG))
                .corner_radius(theme::RADIUS_CARD)
                .inner_margin(egui::Margin::same(12)),
        )
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.selectable_value(&mut state.active_tab, SettingsTab::Basemap, "Basemap");
                ui.selectable_value(&mut state.active_tab, SettingsTab::CacheGpu, "Cache & GPU");
                ui.selectable_value(
                    &mut state.active_tab,
                    SettingsTab::StacCloud,
                    "STAC / Cloud",
                );
            });
            ui.separator();

            let (date_valid, custom_valid, active_custom_ready, stac_valid) = match state.active_tab
            {
                SettingsTab::Basemap => {
                    let v = show_basemap_tab(ui, settings, offline_locked, state);
                    (
                        v.date_valid,
                        v.custom_valid,
                        v.active_custom_configured,
                        state.draft.stac.validation_error().is_none()
                            && state.draft.geocoder.validation_error().is_none(),
                    )
                }
                SettingsTab::CacheGpu => {
                    show_cache_tab(
                        ui,
                        disk_status,
                        &mut state.draft.disk_cache_max_mb,
                        &mut state.draft.gpu_tile_cache_max_mb,
                        &mut state.draft.fallback_font_path,
                        state.fallback_font_error.as_deref(),
                        &mut actions,
                    );
                    (
                        validate_gibs_date(&state.draft.gibs_date),
                        state.custom_validation().is_ok(),
                        false,
                        state.draft.stac.validation_error().is_none()
                            && state.draft.geocoder.validation_error().is_none(),
                    )
                }
                SettingsTab::StacCloud => {
                    let stac_valid =
                        show_stac_tab(ui, &mut state.draft.stac, &mut state.draft.geocoder);
                    (
                        validate_gibs_date(&state.draft.gibs_date),
                        state.custom_validation().is_ok(),
                        false,
                        stac_valid,
                    )
                }
            };

            let basemap_valid = (state.draft.active_basemap != BasemapSelection::NasaGibsViirs
                || date_valid)
                && custom_valid;
            let can_apply = basemap_valid && stac_valid;

            ui.separator();
            ui.horizontal(|ui| {
                let apply_clicked = ui
                    .add_enabled_ui(can_apply, |ui| primary_button(ui, "Apply & Save"))
                    .inner
                    .clicked();
                if apply_clicked {
                    actions.push(SettingsAction::ApplyDraft {
                        draft: Box::new(state.draft.clone()),
                        apply_basemap_selection: state.basemap_selected,
                    });
                }
                if state.active_tab == SettingsTab::Basemap
                    && ui
                        .add_enabled(
                            active_custom_ready && stac_valid,
                            egui::Button::new("Use Custom Tile Layer"),
                        )
                        .clicked()
                {
                    let mut next = state.draft.clone();
                    next.active_basemap = BasemapSelection::CustomXyz;
                    actions.push(SettingsAction::ApplyDraft {
                        draft: Box::new(next),
                        apply_basemap_selection: true,
                    });
                }
                if state.active_tab == SettingsTab::Basemap
                    && state.draft.xyz.active_profile().is_some()
                    && ui
                        .add_enabled(
                            active_custom_ready && stac_valid,
                            egui::Button::new("+ Add as Map Overlay"),
                        )
                        .on_hover_text(
                            "Save Custom Tile Layer profiles and add this profile as a transparent Map Overlay",
                        )
                        .clicked()
                {
                    actions.push(SettingsAction::AddActiveXyzAsOverlay(Box::new(
                        state.draft.clone(),
                    )));
                }
                if !basemap_valid && state.active_tab != SettingsTab::Basemap {
                    ui.colored_label(
                        ERROR_TEXT_COLOR,
                        egui::RichText::new("Fix invalid Basemap settings before saving.").small(),
                    );
                } else if !stac_valid && state.active_tab != SettingsTab::StacCloud {
                    ui.colored_label(
                        ERROR_TEXT_COLOR,
                        egui::RichText::new("Fix invalid STAC / Cloud settings before saving.")
                            .small(),
                    );
                }
            });
        });

    state.open = open;
    actions
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn use_custom_tile_layer_button_emits_apply_draft_with_basemap_selection() {
        use crate::ui::test_harness::HeadlessUiHarness;

        let mut settings = AppSettings::default();
        settings.active_basemap = BasemapSelection::CustomXyz;
        settings.xyz.add_profile();
        settings.xyz.ensure_active_profile_mut().url_template =
            "https://tiles.example.org/{z}/{x}/{y}.png".to_owned();
        let disk_status = DiskCacheStatus::default();
        let mut state = SettingsWindowState::new(&settings);
        state.open_tab(&settings, SettingsTab::Basemap);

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
                }) if draft.active_basemap == BasemapSelection::CustomXyz
            ),
            "clicking 'Use Custom Tile Layer' must emit ApplyDraft with apply_basemap_selection=true"
        );

        let normal_apply = harness.click_text("Apply & Save", |ui| {
            show_settings_window(ui.ctx(), &settings, &disk_status, false, &mut state)
                .into_iter()
                .find(|a| matches!(a, SettingsAction::ApplyDraft { .. }))
        });
        assert!(
            matches!(
                normal_apply,
                Some(SettingsAction::ApplyDraft {
                    apply_basemap_selection: false,
                    ..
                })
            ),
            "normal Apply & Save must emit apply_basemap_selection=false"
        );

        state.stage_basemap_selection(BasemapSelection::CustomXyz);
        let staged_apply = harness.click_text("Apply & Save", |ui| {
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
                }) if draft.active_basemap == BasemapSelection::CustomXyz
            ),
            "staged Apply & Save must emit apply_basemap_selection=true"
        );

        state.set_draft_active_basemap(BasemapSelection::CustomXyz);
        let mirrored_apply = harness.click_text("Apply & Save", |ui| {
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
}
