//! Presentation-only 5-Tier Local-First Omnibar widget rendered inside the
//! floating Top Bar.
//!
//! Strictly action-only and `ui_forbidden`-compliant: receives pre-ranked
//! [`OmnibarSuggestion`] DTOs computed outside `ui/` and emits typed
//! [`OmnibarAction`] values without performing coordinate parsing, gazetteer
//! decoding, vector searching, or HTTP requests.

use eframe::egui;

use crate::omnibar::types::{OmnibarSuggestion, OmnibarTarget, OmnibarTier, OnlineGeocodeStatus};

use super::icons::{IconKind, paint_icon};
use super::theme;
use super::widgets::submitted_with_enter;
use super::{BADGE_CLOUD_COLOR, ERROR_TEXT_COLOR, SELECTION_ACCENT_COLOR, WARN_TEXT_COLOR};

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
    /// 1-click opt-in: persist `geocoder.enabled = true` AND immediately submit
    /// the pending query to the online geocoder.
    EnableOnlineSearchAndSubmit(String),
    /// User cleared the Omnibar query (cancels any in-flight online search).
    Clear,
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

const OMNIBAR_MAX_VISIBLE_ROWS: usize = 6;
const OMNIBAR_TWO_LINE_ROW_H_PT: f32 = 46.0;
const OMNIBAR_ONE_LINE_ROW_H_PT: f32 = 28.0;

/// Compute the desired visible height of the Omnibar suggestion scroll list
/// (up to 6 full 2-line rows, clamped to `max_list_h`) so `egui::Area` never
/// ratchets down to `ScrollArea`'s 64 pt floor when suggestions arrive on
/// Frame N+1 after an empty Frame N.
fn desired_suggestions_list_height(suggestions: &[OmnibarSuggestion], max_list_h: f32) -> f32 {
    let visible = suggestions.len().min(OMNIBAR_MAX_VISIBLE_ROWS);
    if visible == 0 {
        return 0.0;
    }
    let rows_h: f32 = suggestions
        .iter()
        .take(visible)
        .map(|s| {
            if s.subtitle.is_empty() {
                OMNIBAR_ONE_LINE_ROW_H_PT
            } else {
                OMNIBAR_TWO_LINE_ROW_H_PT
            }
        })
        .sum();
    let spacing_h = (visible.saturating_sub(1) as f32) * 4.0 + 4.0;
    (rows_h + spacing_h).min(max_list_h)
}

/// Transient UI state for the Top Bar Omnibar input and dropdown popup.
#[derive(Clone, Debug, Default)]
pub(crate) struct OmnibarUiState {
    pub(crate) query: String,
    pub(crate) popup_open: bool,
    pub(crate) has_focus: bool,
    pub(crate) selected_index: usize,
    pub(crate) local_notice: Option<String>,
    pub(crate) request_focus: bool,
    pending_submit: bool,
    #[cfg(test)]
    pub(crate) last_popup_rect: Option<egui::Rect>,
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
        OmnibarTier::Bookmark => SELECTION_ACCENT_COLOR,
        OmnibarTier::VectorFeature => egui::Color32::from_rgb(199, 153, 255),
        OmnibarTier::OfflineGazetteer => egui::Color32::from_rgb(170, 200, 225),
        OmnibarTier::OnlineGeocode => WARN_TEXT_COLOR,
    }
}

/// Render the inline Omnibar search well (magnifying glass icon + singleline
/// input + clear `×`, NO `"Go"` button — Enter submits) and floating
/// suggestion dropdown (`Order::Foreground`), pushing emitted
/// [`OmnibarAction`]s into `actions`.
pub(crate) fn show_omnibar(
    ui: &mut egui::Ui,
    inputs: OmnibarInputs<'_>,
    desired_width: f32,
    state: &mut OmnibarUiState,
    actions: &mut Vec<OmnibarAction>,
) -> egui::Rect {
    let total_width = desired_width.clamp(140.0, 400.0);
    let mut action_emitted_from_popup = false;

    let mut edit_resp_opt: Option<egui::Response> = None;
    let mut clear_clicked = false;
    let well_resp = egui::Frame::NONE
        .fill(theme::INPUT_WELL_BG)
        .stroke(egui::Stroke::new(1.0, theme::HAIRLINE_BORDER_STRONG))
        .corner_radius(theme::RADIUS_CONTROL)
        .inner_margin(egui::Margin::symmetric(6, 2))
        .show(ui, |ui| {
            ui.set_width((total_width - 12.0).max(120.0));
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                let (icon_rect, _) =
                    ui.allocate_exact_size(egui::vec2(14.0, 14.0), egui::Sense::hover());
                paint_icon(ui.painter(), icon_rect, IconKind::Search, theme::TEXT_MUTED);

                let clear_reserve = if state.query.is_empty() { 0.0 } else { 18.0 };
                let text_w = (ui.available_width() - clear_reserve).max(80.0);
                let resp = ui
                    .add(
                        egui::TextEdit::singleline(&mut state.query)
                            .id_salt("omnibar_search_input")
                            .frame(egui::Frame::NONE)
                            .desired_width(text_w)
                            .hint_text("Search coords, MGRS, bookmark, or place…"),
                    )
                    .on_hover_text(
                        "Search coordinates, MGRS, bookmarks, parcels, or places (/ or Ctrl+K)",
                    );
                if std::mem::take(&mut state.request_focus) {
                    resp.request_focus();
                }
                edit_resp_opt = Some(resp);

                if !state.query.is_empty()
                    && ui
                        .add(
                            egui::Button::new(
                                egui::RichText::new("×").small().color(theme::TEXT_MUTED),
                            )
                            .frame(false),
                        )
                        .on_hover_text("Clear search")
                        .clicked()
                {
                    clear_clicked = true;
                }
            });
        })
        .response;

    let Some(edit_resp) = edit_resp_opt else {
        state.has_focus = false;
        return well_resp.rect;
    };
    state.has_focus = edit_resp.has_focus();

    if edit_resp.has_focus() {
        ui.painter().rect_stroke(
            well_resp.rect,
            theme::RADIUS_CONTROL,
            egui::Stroke::new(1.0, theme::ACTIVE_BORDER),
            egui::StrokeKind::Inside,
        );
    }

    if clear_clicked {
        state.clear();
        actions.push(OmnibarAction::Clear);
        return well_resp.rect;
    }

    let query_changed = edit_resp.changed();
    if query_changed {
        state.selected_index = 0;
        state.local_notice = None;
        state.pending_submit = false;
        state.popup_open = !state.query.trim().is_empty() || !inputs.suggestions.is_empty();
        actions.push(OmnibarAction::QueryChanged(state.query.clone()));
    }

    if edit_resp.gained_focus() {
        if !state.query.is_empty()
            && let Some(mut text_state) = egui::TextEdit::load_state(ui.ctx(), edit_resp.id)
        {
            let char_count = state.query.chars().count();
            text_state
                .cursor
                .set_char_range(Some(egui::text::CCursorRange::two(
                    egui::text::CCursor::new(0),
                    egui::text::CCursor::new(char_count),
                )));
            text_state.store(ui.ctx(), edit_resp.id);
        }
        if !state.query.trim().is_empty() || !inputs.suggestions.is_empty() {
            state.popup_open = true;
        }
    }

    // `Escape` unfocuses `TextEdit` inside `egui::Memory::begin_pass` before
    // `show_omnibar` runs, so check it outside `edit_resp.has_focus()`, while
    // yielding to any open `egui::Popup` and requiring unmodified `Escape`.
    if (state.popup_open || (edit_resp.lost_focus() && !state.query.is_empty()))
        && !egui::Popup::is_any_open(ui.ctx())
        && ui.input(|i| i.modifiers.is_none() && i.key_pressed(egui::Key::Escape))
    {
        state.clear();
        actions.push(OmnibarAction::Clear);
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

    // If the text changed on the same frame as Enter (e.g. paste + Enter),
    // `inputs.suggestions` still reflects the previous query; defer by one
    // repaint frame so submission executes against the freshly ranked list.
    if query_changed {
        if enter_pressed && !state.query.trim().is_empty() {
            state.pending_submit = true;
            ui.ctx().request_repaint();
        }
    } else if enter_pressed || std::mem::take(&mut state.pending_submit) {
        let trimmed = state.query.trim().to_owned();
        if let Some(chosen) = inputs
            .suggestions
            .get(state.selected_index)
            .or_else(|| inputs.suggestions.first())
            && (!trimmed.is_empty() || state.popup_open)
        {
            actions.push(OmnibarAction::SelectSuggestion(chosen.target.clone()));
            state.close_popup();
        } else if !trimmed.is_empty() {
            state.popup_open = true;
            if inputs.online_enabled && !inputs.offline_mode {
                state.local_notice = None;
                actions.push(OmnibarAction::SubmitOnlineSearch(trimmed));
            } else if inputs.offline_mode {
                state.local_notice = Some(format!(
                    "No local match (Offline Mode · {} offline places)",
                    format_place_count(inputs.gazetteer_count),
                ));
            } else {
                state.local_notice = None;
            }
        }
    }

    let trimmed_query = state.query.trim().to_owned();
    let mut popup_rect: Option<egui::Rect> = None;

    if state.popup_open && (!trimmed_query.is_empty() || !inputs.suggestions.is_empty()) {
        let content_rect = ui.ctx().content_rect();
        let popup_width = total_width
            .max(360.0)
            .min((content_rect.width() - 16.0).max(200.0));
        let max_left = (content_rect.right() - popup_width - 8.0).max(content_rect.left() + 8.0);
        let popup_left = well_resp
            .rect
            .left()
            .clamp(content_rect.left() + 8.0, max_left);
        let popup_top = well_resp.rect.bottom() + 4.0;

        let area_resp = egui::Area::new(egui::Id::unique("omnibar_dropdown_popup"))
            .order(egui::Order::Foreground)
            .fixed_pos(egui::pos2(popup_left, popup_top))
            .show(ui.ctx(), |ui| {
            egui::Frame::NONE
                .fill(theme::POPUP_MENU_BG)
                .stroke(egui::Stroke::new(1.0, theme::HAIRLINE_BORDER_STRONG))
                .corner_radius(theme::RADIUS_CARD)
                .inner_margin(egui::Margin::same(8))
                .show(ui, |ui| {
                    ui.set_width(popup_width - 16.0);
                    ui.set_max_width(popup_width - 16.0);

                    if trimmed_query.is_empty() {
                        ui.label(
                            egui::RichText::new("SAVED BOOKMARKS")
                                .small()
                                .strong()
                                .color(theme::TEXT_MUTED),
                        );
                        ui.add_space(2.0);
                    }

                    if !inputs.suggestions.is_empty() {
                        let max_list_h =
                            (content_rect.bottom() - popup_top - 110.0).clamp(120.0, 420.0);
                        let desired_list_h =
                            desired_suggestions_list_height(inputs.suggestions, max_list_h);
                        let list_max_h = if inputs.suggestions.len() <= OMNIBAR_MAX_VISIBLE_ROWS {
                            max_list_h
                        } else {
                            desired_list_h
                        };
                        egui::ScrollArea::vertical()
                            .id_salt("omnibar_suggestions_scroll")
                            .min_scrolled_height(desired_list_h)
                            .max_height(list_max_h)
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

                    if trimmed_query.is_empty() {
                        return;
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

                    let has_status = !matches!(inputs.online_status, OnlineGeocodeStatus::Idle)
                        || state.local_notice.is_some()
                        || online_attribution.is_some();
                    let show_osm_opt_in_footer = !inputs.online_enabled
                        && !inputs.offline_mode
                        && !matches!(inputs.online_status, OnlineGeocodeStatus::Searching { .. });
                    if !inputs.suggestions.is_empty()
                        && (has_status || inputs.online_enabled || show_osm_opt_in_footer)
                    {
                        ui.separator();
                    }

                    if let Some(attr) = online_attribution {
                        ui.label(egui::RichText::new(attr).small().color(theme::TEXT_MUTED));
                    }

                    match inputs.online_status {
                        OnlineGeocodeStatus::Idle => {}
                        OnlineGeocodeStatus::Searching { query } => {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label(
                                    egui::RichText::new(format!("Searching online for '{query}'…"))
                                        .small()
                                        .color(theme::TEXT_MUTED),
                                );
                            });
                        }
                        OnlineGeocodeStatus::NoResults { query } => {
                            ui.label(
                                egui::RichText::new(format!("No online results for '{query}'."))
                                    .small()
                                    .color(theme::TEXT_MUTED),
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
                    } else if show_osm_opt_in_footer {
                        let tip = format!(
                            "Enable Enter-only OpenStreetMap Nominatim geocoding (© OpenStreetMap contributors ODbL) and search immediately\nOffline gazetteer covers {} world places",
                            format_place_count(inputs.gazetteer_count),
                        );
                        if show_osm_search_action_row(ui, &tip) {
                            state.local_notice = None;
                            actions.push(OmnibarAction::EnableOnlineSearchAndSubmit(
                                trimmed_query.clone(),
                            ));
                            action_emitted_from_popup = true;
                        }
                    } else if inputs.suggestions.is_empty()
                        && inputs.offline_mode
                        && state.local_notice.is_none()
                    {
                        ui.label(
                            egui::RichText::new("No local match · Offline Mode")
                                .small()
                                .color(theme::TEXT_MUTED),
                        )
                        .on_hover_text(format!(
                            "Offline gazetteer covers {} world places. Try coordinates/MGRS or loaded parcels.",
                            format_place_count(inputs.gazetteer_count),
                        ));
                    }
                });
        });
        popup_rect = Some(area_resp.response.rect);
    }

    #[cfg(test)]
    {
        state.last_popup_rect = popup_rect;
    }

    // Close dropdown when clicking outside the input well and popup.
    if state.popup_open
        && !action_emitted_from_popup
        && !enter_pressed
        && let Some(p_rect) = popup_rect
    {
        let clicked_outside = ui.input(|i| {
            i.pointer.primary_clicked()
                && i.pointer
                    .interact_pos()
                    .is_some_and(|pos| !well_resp.rect.contains(pos) && !p_rect.contains(pos))
        });
        if clicked_outside {
            state.close_popup();
        }
    }

    well_resp.rect
}

fn show_osm_search_action_row(ui: &mut egui::Ui, tooltip: &str) -> bool {
    let row_resp = egui::Frame::NONE
        .fill(theme::ELEVATED_CARD_BG)
        .stroke(egui::Stroke::new(1.0, theme::HAIRLINE_BORDER))
        .corner_radius(theme::RADIUS_CONTROL)
        .inner_margin(egui::Margin::symmetric(8, 5))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let (icon_rect, _) =
                    ui.allocate_exact_size(egui::vec2(13.0, 13.0), egui::Sense::hover());
                paint_icon(
                    ui.painter(),
                    icon_rect,
                    IconKind::Search,
                    theme::ACCENT_HOVER,
                );
                ui.add(
                    egui::Label::new(
                        egui::RichText::new("Search worldwide with OpenStreetMap ↗")
                            .small()
                            .strong()
                            .color(theme::ACCENT_HOVER),
                    )
                    .truncate()
                    .selectable(false),
                );
            });
        })
        .response;

    let click_resp = ui
        .interact(
            row_resp.rect,
            ui.scope_id().with("omnibar_osm_opt_in_row"),
            egui::Sense::click(),
        )
        .on_hover_text(tooltip);
    if click_resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        ui.painter().rect_stroke(
            row_resp.rect,
            theme::RADIUS_CONTROL,
            egui::Stroke::new(1.0, theme::ACTIVE_BORDER),
            egui::StrokeKind::Inside,
        );
    }
    click_resp.clicked()
}

fn show_suggestion_row(
    ui: &mut egui::Ui,
    idx: usize,
    suggestion: &OmnibarSuggestion,
    selected: bool,
) -> bool {
    let badge_color = tier_badge_color(suggestion.tier);
    let bg = if selected {
        theme::ACCENT_FILL_SUBTLE
    } else {
        egui::Color32::TRANSPARENT
    };

    let row_resp = egui::Frame::NONE
        .fill(bg)
        .corner_radius(4.0)
        .inner_margin(egui::Margin::symmetric(6, 4))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                egui::Sides::new().shrink_left().show(
                    ui,
                    |ui| {
                        ui.add(
                            egui::Label::new(egui::RichText::new(&suggestion.title).strong())
                                .truncate()
                                .selectable(false),
                        );
                    },
                    |ui| {
                        ui.label(
                            egui::RichText::new(suggestion.tier.badge_label())
                                .small()
                                .strong()
                                .color(badge_color),
                        );
                    },
                );
                if !suggestion.subtitle.is_empty() {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(&suggestion.subtitle)
                                .small()
                                .color(theme::TEXT_MUTED),
                        )
                        .truncate()
                        .selectable(false),
                    );
                }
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
