//! Presentation-only 5-Tier Local-First Omnibar widget rendered inside the top
//! toolbar.
//!
//! Strictly action-only and `ui_forbidden`-compliant: receives pre-ranked
//! [`OmnibarSuggestion`] DTOs computed outside `ui/` and emits typed
//! [`OmnibarAction`] values without performing coordinate parsing, gazetteer
//! decoding, vector searching, or HTTP requests.

use eframe::egui;

use crate::omnibar::types::{OmnibarSuggestion, OmnibarTarget, OmnibarTier, OnlineGeocodeStatus};

use super::settings::SettingsTab;
use super::widgets::submitted_with_enter;
use super::{
    BADGE_CLOUD_COLOR, BADGE_RECIPE_COLOR, ERROR_TEXT_COLOR, SELECTION_ACCENT_COLOR,
    WARN_TEXT_COLOR, WorkspaceCommand,
};

/// User intent emitted by the Omnibar widget and handled by `VeldmapApp`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum OmnibarAction {
    /// Text edited by the user (triggers `< 1 ms`, 0-HTTP local Tiers 1–4
    /// recomputation; NEVER issues an online request).
    QueryChanged(String),
    /// User selected a ranked suggestion from Tiers 1–5 (click or Enter).
    SelectSuggestion(OmnibarTarget),
    /// Explicit Enter-only or button-triggered Tier 5 Nominatim lookup.
    SubmitOnlineSearch(String),
    /// User cleared the Omnibar query (cancels any in-flight online search).
    Clear,
    /// Shared cross-panel workspace command (e.g. open Settings -> STAC / Cloud).
    Workspace(WorkspaceCommand),
}

/// Read-only inputs rendered by the Omnibar widget.
#[derive(Clone, Copy)]
pub(crate) struct OmnibarInputs<'a> {
    pub(crate) suggestions: &'a [OmnibarSuggestion],
    pub(crate) gazetteer_count: usize,
    pub(crate) online_enabled: bool,
    pub(crate) offline_mode: bool,
    pub(crate) online_status: &'a OnlineGeocodeStatus,
    pub(crate) geocoder_attribution: Option<&'a str>,
}

fn format_place_count(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (idx, ch) in s.chars().enumerate() {
        if idx > 0 && (s.len() - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Transient UI state for the toolbar Omnibar input and dropdown popup.
#[derive(Clone, Debug, Default)]
pub(crate) struct OmnibarUiState {
    pub(crate) query: String,
    pub(crate) popup_open: bool,
    pub(crate) selected_index: usize,
    pub(crate) local_notice: Option<String>,
    pending_submit: bool,
}

impl OmnibarUiState {
    /// Current raw query string in the Omnibar input box.
    pub(crate) fn query(&self) -> &str {
        &self.query
    }

    /// Close the suggestion dropdown and clear any inline notice.
    pub(crate) fn close_popup(&mut self) {
        self.popup_open = false;
        self.selected_index = 0;
        self.local_notice = None;
        self.pending_submit = false;
    }

    /// Clear the query text, close the dropdown, and clear inline notices.
    pub(crate) fn clear(&mut self) {
        self.query.clear();
        self.close_popup();
    }
}

fn tier_badge_color(tier: OmnibarTier) -> egui::Color32 {
    match tier {
        OmnibarTier::Coordinates => BADGE_CLOUD_COLOR,
        OmnibarTier::Site => BADGE_RECIPE_COLOR,
        OmnibarTier::Bookmark => SELECTION_ACCENT_COLOR,
        OmnibarTier::VectorFeature => egui::Color32::from_rgb(199, 153, 255),
        OmnibarTier::OfflineGazetteer => egui::Color32::from_rgb(170, 200, 225),
        OmnibarTier::OnlineGeocode => WARN_TEXT_COLOR,
    }
}

/// Render the inline Omnibar search input and floating suggestion dropdown,
/// pushing emitted [`OmnibarAction`]s into `actions`.
pub(crate) fn show_omnibar(
    ui: &mut egui::Ui,
    inputs: OmnibarInputs<'_>,
    state: &mut OmnibarUiState,
    actions: &mut Vec<OmnibarAction>,
) -> egui::Rect {
    let viewport_width = ui.ctx().content_rect().width();
    let input_width = if viewport_width < 1020.0 {
        165.0
    } else {
        220.0
    };

    let mut action_emitted_from_popup = false;

    let edit_resp = ui.add(
        egui::TextEdit::singleline(&mut state.query)
            .id_salt("omnibar_search_input")
            .desired_width(input_width)
            .hint_text("Search coords, MGRS, Site, parcel, or place…"),
    );

    let query_changed = edit_resp.changed();
    if query_changed {
        state.selected_index = 0;
        state.local_notice = None;
        state.pending_submit = false;
        state.popup_open = !state.query.trim().is_empty();
        actions.push(OmnibarAction::QueryChanged(state.query.clone()));
    }

    if edit_resp.gained_focus() && !state.query.trim().is_empty() {
        state.popup_open = true;
    }

    // `Escape` unfocuses `TextEdit` inside `egui::Memory::begin_pass` before
    // `show_omnibar` runs, so check it outside `edit_resp.has_focus()`, while
    // yielding to any open `egui::Popup` and requiring unmodified `Escape`.
    if state.popup_open
        && !egui::Popup::is_any_open(ui.ctx())
        && ui.input(|i| i.modifiers.is_none() && i.key_pressed(egui::Key::Escape))
    {
        state.close_popup();
    }

    // Keyboard navigation while focused in the Omnibar input.
    if state.popup_open && edit_resp.has_focus() {
        let count = inputs.suggestions.len();
        if count > 0 {
            if state.selected_index >= count {
                state.selected_index = count - 1;
            }
            if ui.input(|i| i.key_pressed(egui::Key::ArrowDown)) {
                state.selected_index = (state.selected_index + 1) % count;
            }
            if ui.input(|i| i.key_pressed(egui::Key::ArrowUp)) {
                state.selected_index = if state.selected_index == 0 {
                    count - 1
                } else {
                    state.selected_index - 1
                };
            }
        }
    } else if !inputs.suggestions.is_empty() && state.selected_index >= inputs.suggestions.len() {
        state.selected_index = inputs.suggestions.len() - 1;
    }

    let enter_pressed = submitted_with_enter(ui, &edit_resp);

    if !state.query.is_empty() && ui.small_button("×").on_hover_text("Clear search").clicked() {
        state.clear();
        actions.push(OmnibarAction::Clear);
    }

    let go_resp = ui.button("Go").on_hover_text(
        "Jump to selected local match, or submit Enter-only online geocoder search when enabled",
    );
    let go_clicked = go_resp.clicked();

    // If the text changed on the same frame as Enter/Go (e.g. paste + Enter),
    // `inputs.suggestions` still reflects the previous query; defer by one
    // repaint frame so submission executes against the freshly ranked list.
    if query_changed {
        if (enter_pressed || go_clicked) && !state.query.trim().is_empty() {
            state.pending_submit = true;
            ui.ctx().request_repaint();
        }
    } else if enter_pressed || go_clicked || std::mem::take(&mut state.pending_submit) {
        let trimmed = state.query.trim().to_owned();
        if !trimmed.is_empty() {
            if let Some(chosen) = inputs
                .suggestions
                .get(state.selected_index)
                .or_else(|| inputs.suggestions.first())
            {
                actions.push(OmnibarAction::SelectSuggestion(chosen.target.clone()));
                state.close_popup();
            } else {
                state.popup_open = true;
                if inputs.online_enabled && !inputs.offline_mode {
                    state.local_notice = None;
                    actions.push(OmnibarAction::SubmitOnlineSearch(trimmed));
                } else if inputs.offline_mode {
                    state.local_notice = Some(format!(
                        "No local match · Offline gazetteer covers {} world places \
                         (try coordinates/MGRS or loaded parcels; Online Geocoder blocked in \
                         Offline Mode).",
                        format_place_count(inputs.gazetteer_count),
                    ));
                } else {
                    state.local_notice = Some(format!(
                        "No local match · Offline gazetteer covers {} world places. \
                         Try coordinates/MGRS or enable Online Geocoder in Settings.",
                        format_place_count(inputs.gazetteer_count),
                    ));
                }
            }
        }
    }

    let trimmed_query = state.query.trim().to_owned();
    let mut popup_rect: Option<egui::Rect> = None;

    if state.popup_open && !trimmed_query.is_empty() {
        let content_rect = ui.ctx().content_rect();
        let popup_width = 360.0_f32.min((content_rect.width() - 16.0).max(200.0));
        let max_left = (content_rect.right() - popup_width - 8.0).max(content_rect.left() + 8.0);
        let popup_left = edit_resp
            .rect
            .left()
            .clamp(content_rect.left() + 8.0, max_left);
        let popup_top = edit_resp.rect.bottom() + 2.0;

        let area_resp = egui::Area::new(egui::Id::unique("omnibar_dropdown_popup"))
            .order(egui::Order::Foreground)
            .fixed_pos(egui::pos2(popup_left, popup_top))
            .show(ui.ctx(), |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.set_width(popup_width);
                    ui.set_max_width(popup_width);

                    if !inputs.suggestions.is_empty() {
                        let max_list_h =
                            (content_rect.bottom() - popup_top - 110.0).clamp(120.0, 420.0);
                        egui::ScrollArea::vertical()
                            .id_salt("omnibar_suggestions_scroll")
                            .max_height(max_list_h)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                for (idx, suggestion) in inputs.suggestions.iter().enumerate() {
                                    let is_selected = idx == state.selected_index;
                                    let row_clicked =
                                        show_suggestion_row(ui, idx, suggestion, is_selected);
                                    if row_clicked {
                                        actions.push(OmnibarAction::SelectSuggestion(
                                            suggestion.target.clone(),
                                        ));
                                        state.close_popup();
                                        action_emitted_from_popup = true;
                                        break;
                                    }
                                }
                            });
                    }

                    let has_online_results = inputs
                        .suggestions
                        .iter()
                        .any(|s| s.tier == OmnibarTier::OnlineGeocode);
                    let online_attribution = if has_online_results {
                        inputs
                            .geocoder_attribution
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                    } else {
                        None
                    };

                    // Status, mandatory Tier-5 attribution & explicit Enter-only online geocoder footer.
                    let has_status = !matches!(inputs.online_status, OnlineGeocodeStatus::Idle)
                        || state.local_notice.is_some()
                        || online_attribution.is_some();
                    if !inputs.suggestions.is_empty() && (has_status || inputs.online_enabled) {
                        ui.separator();
                    }

                    if let Some(attr) = online_attribution {
                        ui.label(egui::RichText::new(attr).small().weak());
                    }

                    match inputs.online_status {
                        OnlineGeocodeStatus::Idle => {}
                        OnlineGeocodeStatus::Searching { query } => {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label(
                                    egui::RichText::new(format!("Searching online for '{query}'…"))
                                        .small()
                                        .weak(),
                                );
                            });
                        }
                        OnlineGeocodeStatus::NoResults { query } => {
                            ui.label(
                                egui::RichText::new(format!("No online results for '{query}'."))
                                    .small()
                                    .weak(),
                            );
                        }
                        OnlineGeocodeStatus::Error(err) => {
                            ui.label(egui::RichText::new(err).small().color(ERROR_TEXT_COLOR));
                        }
                    }

                    if let Some(notice) = &state.local_notice {
                        ui.label(egui::RichText::new(notice).small().color(WARN_TEXT_COLOR));
                    }

                    if inputs.online_enabled
                        && !inputs.offline_mode
                        && !matches!(inputs.online_status, OnlineGeocodeStatus::Searching { .. })
                    {
                        if inputs.suggestions.is_empty()
                            && matches!(inputs.online_status, OnlineGeocodeStatus::Idle)
                            && state.local_notice.is_none()
                        {
                            ui.label(
                                egui::RichText::new(format!(
                                    "No local match · Offline gazetteer covers {} world \
                                     places. Try coordinates/MGRS or search online:",
                                    format_place_count(inputs.gazetteer_count),
                                ))
                                .small()
                                .weak(),
                            );
                        }
                        let online_btn_label = format!("Search online: \"{trimmed_query}\"");
                        if ui
                            .small_button(online_btn_label)
                            .on_hover_text(
                                "Explicit one-shot Nominatim lookup (1 req/s, cached locally)",
                            )
                            .clicked()
                        {
                            state.local_notice = None;
                            actions.push(OmnibarAction::SubmitOnlineSearch(trimmed_query.clone()));
                            action_emitted_from_popup = true;
                        }
                    } else if inputs.suggestions.is_empty() {
                        if inputs.offline_mode {
                            if state.local_notice.is_none() {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "No local match · Offline gazetteer covers {} \
                                         world places (try coordinates/MGRS or loaded parcels; \
                                         Online Geocoder blocked in Offline Mode).",
                                        format_place_count(inputs.gazetteer_count),
                                    ))
                                    .small()
                                    .weak(),
                                );
                            }
                        } else if !inputs.online_enabled {
                            if state.local_notice.is_none() {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "No local match · Offline gazetteer covers {} \
                                         world places. Try coordinates/MGRS, loaded parcels, or \
                                         opt-in Online Geocoder:",
                                        format_place_count(inputs.gazetteer_count),
                                    ))
                                    .small()
                                    .weak(),
                                );
                            }
                            if ui
                                .small_button("Enable Online Geocoder…")
                                .on_hover_text(
                                    "Configure opt-in Enter-only Nominatim lookup in Settings",
                                )
                                .clicked()
                            {
                                actions.push(OmnibarAction::Workspace(
                                    WorkspaceCommand::OpenSettings(SettingsTab::StacCloud),
                                ));
                                state.close_popup();
                                action_emitted_from_popup = true;
                            }
                        }
                    }
                });
            });
        popup_rect = Some(area_resp.response.rect);
    }

    // Close dropdown when clicking outside the input, Go button, and popup.
    if state.popup_open
        && !action_emitted_from_popup
        && !go_clicked
        && !enter_pressed
        && let Some(p_rect) = popup_rect
    {
        let clicked_outside = ui.input(|i| {
            i.pointer.primary_clicked()
                && i.pointer.interact_pos().is_some_and(|pos| {
                    !edit_resp.rect.contains(pos)
                        && !go_resp.rect.contains(pos)
                        && !p_rect.contains(pos)
                })
        });
        if clicked_outside {
            state.close_popup();
        }
    }

    edit_resp.rect
}

fn show_suggestion_row(
    ui: &mut egui::Ui,
    idx: usize,
    suggestion: &OmnibarSuggestion,
    selected: bool,
) -> bool {
    let badge_color = tier_badge_color(suggestion.tier);
    let bg = if selected {
        ui.visuals().selection.bg_fill
    } else {
        egui::Color32::TRANSPARENT
    };

    let row_resp = egui::Frame::NONE
        .fill(bg)
        .corner_radius(3.0)
        .inner_margin(egui::Margin::symmetric(6, 4))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(suggestion.tier.badge_label())
                        .small()
                        .strong()
                        .color(badge_color),
                );
                ui.vertical(|ui| {
                    ui.add(
                        egui::Label::new(egui::RichText::new(&suggestion.title).strong())
                            .truncate()
                            .selectable(false),
                    );
                    if !suggestion.subtitle.is_empty() {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(&suggestion.subtitle).small().weak(),
                            )
                            .truncate()
                            .selectable(false),
                        );
                    }
                });
            });
        })
        .response;

    let click_resp = ui.interact(
        row_resp.rect,
        ui.scope_id().with(("omnibar_row", idx)),
        egui::Sense::click(),
    );
    if click_resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    click_resp.clicked()
}

#[cfg(test)]
#[path = "omnibar_tests.rs"]
mod tests;
