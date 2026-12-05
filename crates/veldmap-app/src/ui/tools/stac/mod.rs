//! Right-docked dark-glass STAC Catalog Search panel (`Order::Background`,
//! mutually exclusive with `Inspector`, `~396 pt` default / `420 pt` max width,
//! single `×` header close button).
//!
//! Opens directly to AOI + Search (zero hardcoded sample scenes), auto-collapses
//! while `draw_aoi_active == true` so the 3D globe is unobstructed during box
//! dragging, and restores immediately upon box completion or `Esc`.
//!
//! Strictly presentation- and action-only (`ui_forbidden`-compliant).

mod aoi_section;
mod item_card;
mod search_form;

use std::collections::BTreeSet;

use eframe::egui;
use veldmap_core::domain::QaMaskSchema;
use veldmap_core::geo::FootprintBounds;

use crate::stac::{
    RedactedUrl, StacCatalogPreset, StacCogAuthMode, StacCogStreamSpec, StacRecipeAssetView,
    StacSearchRequest, StacSortOption, StacTimelineGroupView, StacTimelineMode, StacViewSnapshot,
    rolling_days_utc_interval,
};
use crate::ui::icons::IconKind;
use crate::ui::shell::{SHELL_MARGIN_PT, TOP_CHROME_OFFSET_PT, floating_right_panel_width};
use crate::ui::theme;
use crate::ui::widgets::{
    compact_button, floating_card_frame, icon_button_sized, submitted_with_enter,
};
use crate::ui::{BADGE_RECIPE_COLOR, WorkspaceCommand};
use crate::vectors::VectorLayerSummary;

use aoi_section::show_aoi_section;
use item_card::show_item_card;
use search_form::show_search_form;

/// Default logical width for the right-docked STAC Catalog Search panel.
pub(crate) const STAC_PANEL_DEFAULT_WIDTH_PT: f32 = 396.0;

/// Hard maximum width (logical points) for the right-docked STAC Catalog Search panel.
pub(crate) const STAC_DIALOG_MAX_WIDTH_PT: f32 = 420.0;

/// Selected 1-click date range preset chip in the STAC search form.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum StacDatePreset {
    Any,
    #[default]
    Days30,
    Days90,
    Year1,
    Custom,
}

/// User intent emitted by the standalone STAC Catalog Search dialog and applied
/// by `VeldmapApp`.
#[derive(Clone, Debug)]
pub(crate) enum StacUiAction {
    Workspace(WorkspaceCommand),
    Search(StacSearchRequest),
    LoadMore,
    CancelSearch,
    ClearResults,
    DismissError,
    CaptureViewportAoi,
    ToggleDrawAoiBox,
    ClearAoi,
    CopyAoiGeoJson,
    CopyAoiWkt,
    SelectItem(usize),
    HoverItem(Option<usize>),
    ZoomToExtent(FootprintBounds),
    StreamCog(StacCogStreamSpec),
    OpenRecipe {
        title: String,
        recipe_id: String,
        qa_schema: Option<QaMaskSchema>,
        auth_mode: StacCogAuthMode,
        bands: Vec<StacRecipeAssetView>,
        qa: Option<StacRecipeAssetView>,
    },
    CreateTimeline {
        group_key: String,
        mode: StacTimelineMode,
    },
}

/// Transient form/filter state for the standalone STAC Catalog Search dialog.
#[derive(Clone, Debug)]
pub(crate) struct StacUiState {
    preset: StacCatalogPreset,
    collection_override: String,
    date_preset: StacDatePreset,
    datetime_input: String,
    filter_clouds: bool,
    max_cloud_cover: f32,
    sort_by: StacSortOption,
    limit: usize,
    direct_cog_url: RedactedUrl,
    direct_cog_title: String,
    direct_cog_use_custom_auth: bool,
    copy_notice: Option<String>,
    timeline_group_idx: usize,
    timeline_mode_idx: usize,
    /// Item IDs whose `▸ Bands (N)` asset list is currently expanded.
    expanded_band_items: BTreeSet<String>,
}

impl Default for StacUiState {
    fn default() -> Self {
        Self {
            preset: StacCatalogPreset::default(),
            collection_override: String::new(),
            date_preset: StacDatePreset::Days30,
            datetime_input: rolling_days_utc_interval(30),
            filter_clouds: true,
            max_cloud_cover: 20.0,
            sort_by: StacSortOption::Newest,
            limit: 15,
            direct_cog_url: RedactedUrl::default(),
            direct_cog_title: String::new(),
            direct_cog_use_custom_auth: false,
            copy_notice: None,
            timeline_group_idx: 0,
            timeline_mode_idx: 0,
            expanded_band_items: BTreeSet::new(),
        }
    }
}

impl StacUiState {
    pub(crate) fn set_copy_notice(&mut self, notice: String) {
        self.copy_notice = Some(notice);
    }

    pub(crate) fn clear_copy_notice(&mut self) {
        self.copy_notice = None;
    }

    pub(super) fn is_item_bands_expanded(&self, item_id: &str) -> bool {
        self.expanded_band_items.contains(item_id)
    }

    pub(super) fn toggle_item_bands(&mut self, item_id: &str) {
        if !self.expanded_band_items.remove(item_id) {
            self.expanded_band_items.insert(item_id.to_owned());
        }
    }

    #[cfg(test)]
    pub(super) fn date_preset(&self) -> StacDatePreset {
        self.date_preset
    }

    #[cfg(test)]
    pub(super) fn datetime_input(&self) -> &str {
        &self.datetime_input
    }
}

/// Pure helper deciding whether the standalone STAC dialog should be painted on
/// this frame: auto-collapses while `draw_aoi_active == true` and auto-restores
/// immediately once drawing finishes or cancels.
pub(crate) const fn should_render_stac_dialog(open: bool, draw_aoi_active: bool) -> bool {
    open && !draw_aoi_active
}

fn show_direct_cog_section(
    ui: &mut egui::Ui,
    state: &mut StacUiState,
    actions: &mut Vec<StacUiAction>,
) {
    egui::CollapsingHeader::new(egui::RichText::new("Open Direct COG URL").small().strong())
        .id_salt("stac_direct_cog")
        .default_open(false)
        .show(ui, |ui| {
            let resp = ui.add(
                egui::TextEdit::singleline(state.direct_cog_url.as_mut_string())
                    .desired_width(ui.available_width())
                    .hint_text("https://.../scene.tif"),
            );
            let enter = submitted_with_enter(ui, &resp);
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut state.direct_cog_title)
                        .desired_width(160.0)
                        .hint_text("Layer title (optional)"),
                );
                let url_ready = !state.direct_cog_url.as_str().trim().is_empty();
                if ui
                    .add_enabled(url_ready, egui::Button::new("Stream COG").small())
                    .clicked()
                    || (enter && url_ready)
                {
                    let url = RedactedUrl::new(state.direct_cog_url.as_str().trim());
                    let title = state.direct_cog_title.trim().to_owned();
                    let auth_mode = if state.direct_cog_use_custom_auth {
                        StacCogAuthMode::DirectCustom
                    } else {
                        StacCogAuthMode::None
                    };
                    actions.push(StacUiAction::StreamCog(StacCogStreamSpec::direct(
                        url, title, auth_mode,
                    )));
                }
            });
            ui.checkbox(&mut state.direct_cog_use_custom_auth, "Use Custom STAC auth")
                .on_hover_text(
                    "Attach credentials configured in Settings → STAC Catalogs (leave off for public URLs)",
                );
        });
}

fn show_timeline_builder_bar(
    ui: &mut egui::Ui,
    groups: &[StacTimelineGroupView],
    state: &mut StacUiState,
    actions: &mut Vec<StacUiAction>,
) {
    if groups.is_empty() {
        return;
    }
    if state.timeline_group_idx >= groups.len() {
        state.timeline_group_idx = 0;
        state.timeline_mode_idx = 0;
    }
    let Some(initial_group) = groups.get(state.timeline_group_idx) else {
        return;
    };
    if initial_group.available_modes.is_empty() {
        return;
    }
    if state.timeline_mode_idx >= initial_group.available_modes.len() {
        state.timeline_mode_idx = 0;
    }

    crate::ui::widgets::elevated_card_frame().show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.colored_label(
                BADGE_RECIPE_COLOR,
                egui::RichText::new("Timeline").small().strong(),
            );
            ui.weak(
                egui::RichText::new(format!(
                    "{} · {}",
                    initial_group.scene_count, initial_group.date_span
                ))
                .small(),
            );
        });
        ui.horizontal_wrapped(|ui| {
            if groups.len() > 1 {
                egui::ComboBox::from_id_salt("stac_tl_group")
                    .selected_text(egui::RichText::new(&initial_group.group_key).small())
                    .width(78.0)
                    .show_ui(ui, |ui| {
                        for (idx, g) in groups.iter().enumerate() {
                            let label = format!("{} ({})", g.group_key, g.scene_count);
                            if ui
                                .selectable_label(state.timeline_group_idx == idx, label)
                                .clicked()
                            {
                                state.timeline_group_idx = idx;
                                state.timeline_mode_idx = 0;
                            }
                        }
                    });
            }
            let Some(group) = groups.get(state.timeline_group_idx) else {
                return;
            };
            if group.available_modes.is_empty() {
                return;
            }
            let safe_mode_idx = state
                .timeline_mode_idx
                .min(group.available_modes.len().saturating_sub(1));
            state.timeline_mode_idx = safe_mode_idx;
            let Some(selected_mode) = group.available_modes.get(safe_mode_idx) else {
                return;
            };
            egui::ComboBox::from_id_salt("stac_tl_mode")
                .selected_text(egui::RichText::new(selected_mode.label()).small())
                .width(140.0)
                .show_ui(ui, |ui| {
                    for (idx, mode) in group.available_modes.iter().enumerate() {
                        if ui
                            .selectable_label(state.timeline_mode_idx == idx, mode.label())
                            .clicked()
                        {
                            state.timeline_mode_idx = idx;
                        }
                    }
                });
            if compact_button(ui, "Build Timeline")
                .on_hover_text("Create a multi-temporal Timeline layer from these STAC scenes")
                .clicked()
                && let Some(g) = groups.get(state.timeline_group_idx)
                && let Some(m) = g
                    .available_modes
                    .get(
                        state
                            .timeline_mode_idx
                            .min(g.available_modes.len().saturating_sub(1)),
                    )
                    .cloned()
            {
                actions.push(StacUiAction::CreateTimeline {
                    group_key: g.group_key.clone(),
                    mode: m,
                });
            }
        });
    });
}

/// Render the right-docked dark-glass **STAC Catalog Search** panel
/// (`Order::Background` + `.interactable(true)`, mutually exclusive with
/// `Inspector`, `~396 pt` clamped `<= 420 pt`).
///
/// Automatically hides while `draw_aoi_active == true` (leaving `*open == true`)
/// so the user can drag a box cleanly on the unobstructed globe, then restores
/// immediately on box completion or `Esc`.
pub(crate) fn show_stac_dialog(
    ctx: &egui::Context,
    viewport_rect: egui::Rect,
    open: &mut bool,
    stac: &StacViewSnapshot<'_>,
    vectors: &[VectorLayerSummary],
    draw_aoi_active: bool,
    state: &mut StacUiState,
) -> (Vec<StacUiAction>, Option<egui::Rect>) {
    if !should_render_stac_dialog(*open, draw_aoi_active) {
        return (Vec::new(), None);
    }

    let width = floating_right_panel_width(viewport_rect.width(), STAC_PANEL_DEFAULT_WIDTH_PT)
        .min(STAC_DIALOG_MAX_WIDTH_PT);
    let top_y = viewport_rect.top() + TOP_CHROME_OFFSET_PT;
    let height = (viewport_rect.bottom() - top_y - SHELL_MARGIN_PT).max(200.0);
    let pos = egui::pos2(
        (viewport_rect.right() - SHELL_MARGIN_PT - width)
            .max(viewport_rect.left() + SHELL_MARGIN_PT),
        top_y,
    );
    let inner_w = (width - 22.0).max(240.0);
    let inner_h = (height - 22.0).max(160.0);

    let mut actions = Vec::new();
    let mut close_clicked = false;

    let area_resp = egui::Area::new(egui::Id::unique("floating_right_stac_panel"))
        .order(egui::Order::Background)
        .fixed_pos(pos)
        .constrain_to(viewport_rect)
        .interactable(true)
        .show(ctx, |ui| {
            floating_card_frame()
                .show(ui, |ui| {
                    ui.set_min_size(egui::vec2(inner_w, inner_h));
                    ui.set_max_size(egui::vec2(inner_w, inner_h));

                    egui::Sides::new().shrink_left().show(
                        ui,
                        |ui| {
                            ui.label(
                                egui::RichText::new("STAC Catalog Search")
                                    .strong()
                                    .color(theme::TEXT_PRIMARY),
                            );
                        },
                        |ui| {
                            if icon_button_sized(
                                ui,
                                IconKind::Close,
                                22.0,
                                false,
                                true,
                                "Close STAC Search (Esc)",
                            )
                            .clicked()
                            {
                                close_clicked = true;
                            }
                        },
                    );
                    ui.separator();

                    let scroll_h = (ui.available_height()).max(120.0);
                    egui::ScrollArea::vertical()
                        .id_salt("stac_dialog_scroll")
                        .max_height(scroll_h)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.set_max_width((inner_w - 14.0).max(220.0));
                            show_aoi_section(
                                ui,
                                stac,
                                vectors,
                                draw_aoi_active,
                                state,
                                &mut actions,
                            );
                            ui.separator();
                            show_search_form(ui, stac, state, &mut actions);

                            if !stac.items.is_empty() {
                                ui.separator();
                                show_timeline_builder_bar(
                                    ui,
                                    stac.timeline_groups,
                                    state,
                                    &mut actions,
                                );
                                let header = match stac.matched {
                                    Some(total) => {
                                        format!("Results ({} of {total})", stac.items.len())
                                    }
                                    None => format!("Results ({})", stac.items.len()),
                                };
                                ui.strong(header);
                                ui.add_space(4.0);
                                let mut hovered_any = None;
                                for (idx, item) in stac.items.iter().enumerate() {
                                    show_item_card(
                                        ui,
                                        idx,
                                        item,
                                        stac.selected_idx == Some(idx),
                                        state,
                                        &mut hovered_any,
                                        &mut actions,
                                    );
                                    ui.add_space(4.0);
                                }
                                if hovered_any != stac.hovered_idx {
                                    actions.push(StacUiAction::HoverItem(hovered_any));
                                }
                                if stac.is_loading_more {
                                    ui.horizontal(|ui| {
                                        ui.spinner();
                                        ui.weak(egui::RichText::new("Loading next page…").small());
                                    });
                                } else if stac.can_load_more {
                                    if ui
                                        .button("Load More")
                                        .on_hover_text("Fetch next STAC page")
                                        .clicked()
                                    {
                                        actions.push(StacUiAction::LoadMore);
                                    }
                                } else if stac.reached_page_cap {
                                    ui.weak(
                                        egui::RichText::new(
                                            "Page cap reached (500 items). Narrow AOI or date range.",
                                        )
                                        .small(),
                                    );
                                }
                            }

                            ui.separator();
                            show_direct_cog_section(ui, state, &mut actions);
                        });
                })
                .response
                .rect
        });

    if close_clicked {
        *open = false;
    }
    (actions, Some(area_resp.inner))
}

#[cfg(test)]
#[path = "stac_tests.rs"]
mod tests;
