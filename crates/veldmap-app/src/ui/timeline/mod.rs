//! Contextual bottom-center floating dark-glass **Timeline Filmstrip Dock**
//! (`Order::Background` + `.interactable(true)`), rendered **ONLY** when a
//! temporal layer (`CatalogMosaic`, `Timeline`) or `NasaGibsViirs` basemap is
//! active.
//!
//! Strictly presentation-only (`ui_forbidden`-compliant).

mod browse;
mod clouds_popover;
mod date_popover;
mod track;

use std::collections::BTreeMap;

use eframe::egui;
use veldmap_core::clock::{DEFAULT_COMPOSITE_WINDOW_DAYS, SceneClock, SceneTemporalMode, UtcDate};
use veldmap_core::domain::QaMaskSchema;

use crate::layers::{
    DiscoveredTick, LayerId, LayerSummary, LayerSummaryKind, TimelineEpochLoadState,
    find_primary_temporal_layer,
};
use crate::storage::settings::BasemapSelection;

use super::layers::catalog_mosaic::format_catalog_mosaic_status;
use super::shell::SHELL_MARGIN_PT;
use super::theme;
use super::widgets::{compact_button, small_mono};
use super::{BADGE_CLOUD_COLOR, BADGE_RECIPE_COLOR, SELECTION_ACCENT_COLOR, WARN_TEXT_COLOR};

pub(crate) use browse::{
    BROWSE_SPAN_PRESETS, CompareStepBound, GIBS_VIIRS_ARCHIVE_MIN, SENTINEL2_ARCHIVE_MIN,
    TimelineBrowseSpan, TimelineBrowseState, TimelineSourceKind, clamp_step_epoch_a_days,
    resolve_step_acquisition_with_bound,
};
#[cfg(test)]
pub(crate) use browse::{DEFAULT_BROWSE_SPAN_DAYS, resolve_step_acquisition};
#[cfg(test)]
pub(crate) use clouds_popover::plain_english_qa_groups;
#[cfg(test)]
pub(crate) use date_popover::iso_weekday_zero_based;
#[cfg(test)]
pub(crate) use track::{date_to_track_x, format_tick_hover_tooltip, track_x_to_date};

use clouds_popover::show_clouds_mask_popover;
use date_popover::{MONTH_ABBREVS, show_date_calendar_popover};
use track::{show_tick_hover_tooltip, show_tick_track};

/// Generous interactive height (pt) for Row 1 primary controls.
const ROW1_CTRL_HEIGHT_PT: f32 = 28.0;

/// Return `true` only when the scene contains a temporal layer
/// (`CatalogMosaic` or `Timeline`) or `BasemapSelection::NasaGibsViirs` is active.
pub(crate) fn should_show_timeline(
    layers: &[LayerSummary],
    active_basemap: BasemapSelection,
) -> bool {
    if active_basemap == BasemapSelection::NasaGibsViirs {
        return true;
    }
    layers.iter().any(|layer| {
        matches!(
            layer.kind,
            LayerSummaryKind::CatalogMosaic(_) | LayerSummaryKind::Timeline(_)
        )
    })
}

/// Which epoch handle receives direct acquisition-tick clicks / scrubbing while
/// `Compare A <-> B` mode is active.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum CompareDateFocus {
    /// Assign clicked/scrubbed ticks directly to pre-event reference `Epoch A`.
    PreA,
    /// Assign clicked/scrubbed ticks directly to post-event active `Epoch B`.
    #[default]
    PostB,
}

/// Transient UI state for the floating contextual Timeline Filmstrip Dock.
#[derive(Clone, Debug)]
pub(crate) struct TimelineState {
    pub(crate) compare_focus: CompareDateFocus,
    pub(crate) browse: TimelineBrowseState,
    pub(crate) last_composite_window_days: u16,
    pub(super) date_input: String,
    pub(super) date_input_error: Option<String>,
    pub(super) picker_year: i32,
    pub(super) picker_month: u8,
    pub(super) custom_start_input: String,
    pub(super) custom_end_input: String,
    pub(super) custom_range_error: Option<String>,
    pub(super) picker_was_open: bool,
}

impl Default for TimelineState {
    fn default() -> Self {
        let today = UtcDate::today_utc();
        Self {
            compare_focus: CompareDateFocus::PostB,
            browse: TimelineBrowseState::default(),
            last_composite_window_days: DEFAULT_COMPOSITE_WINDOW_DAYS,
            date_input: String::new(),
            date_input_error: None,
            picker_year: today.year(),
            picker_month: today.month(),
            custom_start_input: String::new(),
            custom_end_input: String::new(),
            custom_range_error: None,
            picker_was_open: false,
        }
    }
}

impl TimelineState {
    pub(super) fn sync_picker_drafts(
        &mut self,
        focus_date: UtcDate,
        range_min: UtcDate,
        range_max: UtcDate,
    ) {
        self.date_input = focus_date.format_iso();
        self.date_input_error = None;
        self.picker_year = focus_date.year();
        self.picker_month = focus_date.month();
        self.custom_start_input = range_min.format_iso();
        self.custom_end_input = range_max.format_iso();
        self.custom_range_error = None;
    }
}

/// Read-only QA pixel-mask snapshot projected from the active temporal layer
/// for the unified **Clouds & Mask** popover.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TimelineQaContext {
    pub(crate) layer_id: LayerId,
    pub(crate) is_catalog: bool,
    pub(crate) schema: QaMaskSchema,
    pub(crate) mask_enabled: bool,
    pub(crate) mask_bits: u32,
    pub(crate) default_mask_bits: u32,
    pub(crate) snow_user_overridden: bool,
    pub(crate) dilation_px: u8,
}

/// Aggregated temporal context projected from the active raster layer stack
/// for [`show_timeline`].
#[derive(Clone, Debug, Default)]
pub(crate) struct TimelineContext {
    /// Active source kind driving adaptive Timeline UI and archive bounds.
    pub(crate) source_kind: TimelineSourceKind,
    /// Sorted unique acquisition ticks across active `CatalogMosaic` /
    /// `Timeline` layers (with cloud cover, snow/ice %, and eligibility).
    pub(crate) ticks: Vec<DiscoveredTick>,
    /// Primary temporal layer `(layer_id, is_catalog)` controlled by the
    /// timeline (preferring the topmost visible `CatalogMosaic`/`Timeline`
    /// before hidden fallbacks).
    pub(crate) active_temporal_layer: Option<(LayerId, bool)>,
    /// Natural `(first_epoch, last_epoch)` bounds for local dated-folder
    /// `Timeline` layers.
    pub(crate) local_date_bounds: Option<(UtcDate, UtcDate)>,
    /// `true` when the active primary `CatalogMosaic` is `too_coarse`.
    pub(crate) too_coarse: bool,
    /// `true` when discovery or primary scene streaming is actively running.
    pub(crate) is_loading: bool,
    /// `true` when the primary temporal layer carries cloud cover metadata
    /// (`CatalogMosaic`, or a `Timeline` whose epochs include cloud cover).
    pub(crate) has_cloud_cover_data: bool,
    /// Active max cloud cover filter (`0..=100%`) on the primary temporal layer.
    pub(crate) max_cloud_cover: Option<f32>,
    /// Winning center-scene acquisition date reported by the active catalog
    /// mosaic, if any.
    pub(crate) winning_center_date: Option<UtcDate>,
    /// Compact scene streaming summary shown inside `Clouds & Mask`.
    pub(crate) scene_status: Option<String>,
    /// Optional pixel quality mask controls for BandMath-backed temporal layers.
    pub(crate) qa: Option<TimelineQaContext>,
}

/// Project a [`TimelineContext`] from the read-only layer summaries slice.
pub(crate) fn project_timeline_context(layers: &[LayerSummary]) -> TimelineContext {
    let mut by_date: BTreeMap<UtcDate, DiscoveredTick> = BTreeMap::new();
    let mut record = |tick: DiscoveredTick| {
        let finite_cloud = tick
            .cloud_cover
            .filter(|c| c.is_finite())
            .map(|c| c.clamp(0.0, 100.0));
        let finite_snow = tick
            .snow_ice_percentage
            .filter(|s| s.is_finite())
            .map(|s| s.clamp(0.0, 100.0));
        let normalized = DiscoveredTick {
            date: tick.date,
            cloud_cover: finite_cloud,
            snow_ice_percentage: finite_snow,
            eligible: tick.eligible,
        };
        by_date
            .entry(tick.date)
            .and_modify(|existing| match (existing.cloud_cover, finite_cloud) {
                (Some(cur), Some(next)) if next < cur => *existing = normalized,
                (None, Some(_)) => *existing = normalized,
                _ => {
                    existing.eligible |= normalized.eligible;
                    if existing.snow_ice_percentage.is_none() {
                        existing.snow_ice_percentage = finite_snow;
                    }
                }
            })
            .or_insert(normalized);
    };

    let mut local_min: Option<UtcDate> = None;
    let mut local_max: Option<UtcDate> = None;
    for layer in layers {
        match &layer.kind {
            LayerSummaryKind::CatalogMosaic(cm) => {
                // `CatalogTemporalMosaic::discovered_ticks()` already retains center-tile
                // ticks through regional zoom-out (`<= 1,000 m/px`) and returns empty at
                // orbital zoom so stale cross-region ticks never leak onto the Timeline.
                for &tick in &cm.discovered_ticks {
                    record(tick);
                }
            }
            LayerSummaryKind::Timeline(tl) => {
                let max_cc = tl.max_cloud_cover.unwrap_or(100.0).clamp(0.0, 100.0);
                for ep in &tl.epochs {
                    if let Some(date) = UtcDate::parse_iso(&ep.date_label) {
                        let eligible = ep
                            .cloud_cover
                            .filter(|c| c.is_finite())
                            .is_none_or(|c| c.clamp(0.0, 100.0) <= max_cc + 1e-4);
                        record(DiscoveredTick::new(date, ep.cloud_cover, None, eligible));
                        local_min = Some(local_min.map_or(date, |cur| cur.min(date)));
                        local_max = Some(local_max.map_or(date, |cur| cur.max(date)));
                    }
                }
            }
            _ => {}
        }
    }

    let primary_temporal = find_primary_temporal_layer(layers);
    let source_kind = match primary_temporal.map(|l| &l.kind) {
        Some(LayerSummaryKind::CatalogMosaic(_)) => TimelineSourceKind::CatalogMosaic,
        Some(LayerSummaryKind::Timeline(_)) => TimelineSourceKind::LocalTimeline,
        _ => TimelineSourceKind::GibsViirsOnly,
    };

    let mut ctx = TimelineContext {
        source_kind,
        ticks: by_date.into_values().collect(),
        active_temporal_layer: primary_temporal
            .map(|l| (l.id, matches!(l.kind, LayerSummaryKind::CatalogMosaic(_)))),
        local_date_bounds: local_min.zip(local_max),
        too_coarse: false,
        ..TimelineContext::default()
    };

    if let Some(layer) = primary_temporal {
        match &layer.kind {
            LayerSummaryKind::CatalogMosaic(cm) => {
                ctx.too_coarse = cm.too_coarse;
                ctx.is_loading = !cm.too_coarse
                    && (cm.is_primary_loading() || cm.background_discovering_pages > 0);
                ctx.has_cloud_cover_data = true;
                ctx.max_cloud_cover = Some(cm.max_cloud_cover);
                ctx.winning_center_date = if layer.visible && !cm.too_coarse {
                    cm.winning_center_date
                } else {
                    None
                };
                ctx.scene_status = Some(format_catalog_mosaic_status(cm));
                if cm.band_math.has_qa {
                    ctx.qa = Some(TimelineQaContext {
                        layer_id: layer.id,
                        is_catalog: true,
                        schema: cm.band_math.qa_schema.clone(),
                        mask_enabled: cm.band_math.qa_mask_enabled,
                        mask_bits: cm.band_math.qa_mask_bits,
                        default_mask_bits: cm.band_math.qa_default_mask_bits,
                        snow_user_overridden: cm.band_math.qa_snow_user_overridden,
                        dilation_px: cm.band_math.qa_dilation_px,
                    });
                }
            }
            LayerSummaryKind::Timeline(tl) => {
                ctx.is_loading = tl
                    .epochs
                    .get(tl.active_idx)
                    .is_some_and(|ep| ep.load_state == TimelineEpochLoadState::Loading);
                ctx.has_cloud_cover_data = tl.has_cloud_cover_data;
                ctx.max_cloud_cover = tl.max_cloud_cover;
                ctx.scene_status = Some(format!(
                    "Timeline · {} / {} epochs",
                    tl.filtered_indices.len(),
                    tl.epochs.len()
                ));
                if let Some(bm) = &tl.band_math
                    && bm.has_qa
                {
                    ctx.qa = Some(TimelineQaContext {
                        layer_id: layer.id,
                        is_catalog: false,
                        schema: bm.qa_schema.clone(),
                        mask_enabled: bm.qa_mask_enabled,
                        mask_bits: bm.qa_mask_bits,
                        default_mask_bits: bm.qa_default_mask_bits,
                        snow_user_overridden: bm.qa_snow_user_overridden,
                        dilation_px: bm.qa_dilation_px,
                    });
                }
            }
            _ => {}
        }
    }

    ctx
}

/// Resolve the valid `(archive_min, archive_max)` bounds for `context`
/// relative to `today`.
pub(crate) fn archive_bounds_for_context(
    context: &TimelineContext,
    active_date: UtcDate,
    today: UtcDate,
) -> (UtcDate, UtcDate) {
    match context.source_kind {
        TimelineSourceKind::CatalogMosaic => (SENTINEL2_ARCHIVE_MIN, today.max(active_date)),
        TimelineSourceKind::GibsViirsOnly => (GIBS_VIIRS_ARCHIVE_MIN, today.max(active_date)),
        TimelineSourceKind::LocalTimeline => match context.local_date_bounds {
            Some((lo, hi)) => (lo, hi),
            None => (active_date.add_days(-30), active_date),
        },
    }
}

/// Read-only inputs for [`show_timeline`].
pub(crate) struct TimelineInputs<'a> {
    pub(crate) clock: SceneClock,
    /// Full archive bounds `(archive_min, archive_max)` for the active source.
    pub(crate) archive_bounds: (UtcDate, UtcDate),
    /// Currently visible track window `(range_min, range_max)`.
    pub(crate) date_range: (UtcDate, UtcDate),
    pub(crate) context: &'a TimelineContext,
}

/// User intents emitted by [`show_timeline`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum TimelineAction {
    SetDate(UtcDate),
    SetEpochA(UtcDate),
    StepAcquisition(i8),
    SetMode(SceneTemporalMode),
    ToggleCompare,
    StepEpochADays(i64),
    StepEpochAAcquisition(i8),
    SetMaxCloudCover {
        layer_id: LayerId,
        is_catalog: bool,
        max_cloud_cover: f32,
        commit: bool,
    },
    SetQaMaskEnabled {
        layer_id: LayerId,
        is_catalog: bool,
        enabled: bool,
    },
    SetQaMaskBits {
        layer_id: LayerId,
        is_catalog: bool,
        mask_bits: u32,
    },
    SetQaDilationPx {
        layer_id: LayerId,
        is_catalog: bool,
        dilation_px: u8,
    },
    /// Smoothly fly camera down to streaming altitude for a `too_coarse` catalog layer.
    ZoomToStreamingAltitude(LayerId),
}

pub(super) fn emit_focused_date(
    target: UtcDate,
    clock: SceneClock,
    compare_focus: CompareDateFocus,
    actions: &mut Vec<TimelineAction>,
) {
    if let Some(cmp) = clock.comparison()
        && compare_focus == CompareDateFocus::PreA
    {
        if target != cmp.epoch_a_date() {
            actions.push(TimelineAction::SetEpochA(target));
        }
    } else if target != clock.active_date() {
        actions.push(TimelineAction::SetDate(target));
    }
}

fn format_short_month_day(date: UtcDate) -> String {
    let mon = MONTH_ABBREVS[usize::from(date.month().saturating_sub(1).min(11))];
    format!("{mon} {:02}", date.day())
}

fn timeline_dock_frame() -> egui::Frame {
    egui::Frame::NONE
        .fill(theme::GLASS_PANEL_BG)
        .stroke(egui::Stroke::new(1.0, theme::HAIRLINE_BORDER_STRONG))
        .corner_radius(theme::RADIUS_CARD)
        .inner_margin(egui::Margin::symmetric(14, 10))
}

fn show_span_pills(
    ui: &mut egui::Ui,
    focus_date: UtcDate,
    archive_min: UtcDate,
    archive_max: UtcDate,
    state: &mut TimelineState,
) {
    egui::Frame::NONE
        .fill(theme::INPUT_WELL_BG)
        .stroke(egui::Stroke::new(1.0, theme::HAIRLINE_BORDER))
        .corner_radius(theme::RADIUS_CONTROL)
        .inner_margin(egui::Margin::same(2))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                for (days, lbl) in BROWSE_SPAN_PRESETS {
                    let active = state.browse.span == TimelineBrowseSpan::Days(days);
                    let btn = egui::Button::new(egui::RichText::new(lbl).small().strong().color(
                        if active {
                            theme::TEXT_PRIMARY
                        } else {
                            theme::TEXT_MUTED
                        },
                    ))
                    .fill(if active {
                        theme::ACCENT_FILL_SUBTLE
                    } else {
                        egui::Color32::TRANSPARENT
                    })
                    .stroke(if active {
                        egui::Stroke::new(1.0, theme::ACTIVE_BORDER)
                    } else {
                        egui::Stroke::NONE
                    })
                    .corner_radius(4.0)
                    .min_size(egui::vec2(26.0, ROW1_CTRL_HEIGHT_PT - 6.0));
                    if ui
                        .add(btn)
                        .on_hover_text(format!("Show {days}-day browse window ({lbl})"))
                        .clicked()
                    {
                        state
                            .browse
                            .set_span_days(days, focus_date, archive_min, archive_max);
                        ui.ctx().request_repaint();
                    }
                }
            });
        });
}

fn show_mode_controls(
    ui: &mut egui::Ui,
    ctx: &egui::Context,
    viewport_rect: egui::Rect,
    clock: SceneClock,
    composite_window_popup_id: egui::Id,
    state: &mut TimelineState,
    actions: &mut Vec<TimelineAction>,
) {
    let is_single = clock.mode().is_single_pass();
    let cf_days = clock
        .mode()
        .window_days()
        .unwrap_or(state.last_composite_window_days);

    egui::Frame::NONE
        .fill(theme::INPUT_WELL_BG)
        .stroke(egui::Stroke::new(1.0, theme::HAIRLINE_BORDER))
        .corner_radius(theme::RADIUS_CONTROL)
        .inner_margin(egui::Margin::same(2))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                let single_btn =
                    egui::Button::new(egui::RichText::new("Single").small().strong().color(
                        if is_single {
                            BADGE_RECIPE_COLOR
                        } else {
                            theme::TEXT_MUTED
                        },
                    ))
                    .fill(if is_single {
                        theme::ACCENT_FILL_SUBTLE
                    } else {
                        egui::Color32::TRANSPARENT
                    })
                    .stroke(if is_single {
                        egui::Stroke::new(1.0, theme::ACTIVE_BORDER)
                    } else {
                        egui::Stroke::NONE
                    })
                    .corner_radius(4.0)
                    .min_size(egui::vec2(44.0, ROW1_CTRL_HEIGHT_PT - 6.0));
                if ui
                    .add(single_btn)
                    .on_hover_text("Single-pass imagery (exact acquisition date)")
                    .clicked()
                    && !is_single
                {
                    actions.push(TimelineAction::SetMode(SceneTemporalMode::SinglePass));
                }

                let cf_btn = egui::Button::new(
                    egui::RichText::new(format!("Cloud-Free {cf_days}d ▾"))
                        .small()
                        .strong()
                        .color(if !is_single {
                            BADGE_CLOUD_COLOR
                        } else {
                            theme::TEXT_MUTED
                        }),
                )
                .fill(if !is_single {
                    theme::ACCENT_FILL_SUBTLE
                } else {
                    egui::Color32::TRANSPARENT
                })
                .stroke(if !is_single {
                    egui::Stroke::new(1.0, theme::ACTIVE_BORDER)
                } else {
                    egui::Stroke::NONE
                })
                .corner_radius(4.0)
                .min_size(egui::vec2(104.0, ROW1_CTRL_HEIGHT_PT - 6.0));
                let cf_btn_resp = ui.add(cf_btn).on_hover_text(if is_single {
                    "Switch to trailing Cloud-Free Composite (click again to choose 7d / 14d / 30d)"
                } else {
                    "Trailing Cloud-Free Composite active (click to choose 7d / 14d / 30d window)"
                });
                if cf_btn_resp.clicked() {
                    if is_single {
                        actions.push(TimelineAction::SetMode(
                            SceneTemporalMode::cloud_free_composite(cf_days),
                        ));
                    } else {
                        egui::Popup::toggle_id(ctx, composite_window_popup_id);
                        ctx.request_repaint();
                    }
                }

                let cf_anchor = egui::pos2(
                    cf_btn_resp.rect.left(),
                    (cf_btn_resp.rect.top() - 8.0).max(viewport_rect.top() + 48.0),
                );
                egui::Popup::new(
                    composite_window_popup_id,
                    ctx.clone(),
                    egui::PopupAnchor::Position(cf_anchor),
                    cf_btn_resp.layer_id,
                )
                .open_memory(None)
                .align(egui::RectAlign::TOP_START)
                .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                .frame(
                    egui::Frame::NONE
                        .fill(theme::POPUP_MENU_BG)
                        .stroke(egui::Stroke::new(1.0, theme::HAIRLINE_BORDER_STRONG))
                        .corner_radius(theme::RADIUS_CARD)
                        .inner_margin(egui::Margin::same(8)),
                )
                .show(|ui| {
                    ui.label(
                        egui::RichText::new("Composite window")
                            .small()
                            .color(theme::TEXT_MUTED),
                    );
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        for days in [7u16, 14, 30] {
                            let active = !is_single && cf_days == days;
                            if ui
                                .add(
                                    egui::Button::new(
                                        egui::RichText::new(format!("{days}d")).small().strong(),
                                    )
                                    .selected(active)
                                    .min_size(egui::vec2(38.0, 24.0)),
                                )
                                .clicked()
                            {
                                state.last_composite_window_days = days;
                                actions.push(TimelineAction::SetMode(
                                    SceneTemporalMode::cloud_free_composite(days),
                                ));
                                ui.close();
                            }
                        }
                    });
                });
            });
        });
}

/// Render the contextual bottom-center floating dark-glass **Timeline Filmstrip
/// Dock** (`Order::Background` + `.interactable(true)`), centered in `safe_rect`
/// with responsive width bounded inside `safe_rect` (`<= 920 pt`, or `<= 620 pt`
/// for GIBS-only).
pub(crate) fn show_timeline(
    ctx: &egui::Context,
    viewport_rect: egui::Rect,
    safe_rect: egui::Rect,
    inputs: TimelineInputs<'_>,
    state: &mut TimelineState,
) -> (Vec<TimelineAction>, egui::Rect) {
    let mut actions = Vec::new();
    let active_date = inputs.clock.active_date();
    let (archive_min, archive_max) = if inputs.archive_bounds.0 <= inputs.archive_bounds.1 {
        inputs.archive_bounds
    } else {
        (inputs.archive_bounds.1, inputs.archive_bounds.0)
    };
    let (range_min, range_max) = if inputs.date_range.0 <= inputs.date_range.1 {
        inputs.date_range
    } else {
        (inputs.date_range.1, inputs.date_range.0)
    };
    let source_kind = inputs.context.source_kind;
    let is_catalog = source_kind == TimelineSourceKind::CatalogMosaic;
    let is_gibs_only = source_kind == TimelineSourceKind::GibsViirsOnly;
    let is_archive = source_kind != TimelineSourceKind::LocalTimeline;

    if let SceneTemporalMode::CloudFreeComposite { window_days } = inputs.clock.mode() {
        state.last_composite_window_days = window_days;
    }
    if inputs.clock.comparison().is_none() {
        state.compare_focus = CompareDateFocus::PostB;
    }

    let date_picker_popup_id = egui::Id::unique("timeline_date_period_popover");
    let composite_window_popup_id = egui::Id::unique("timeline_composite_window_popover");
    let clouds_mask_popup_id = egui::Id::unique("timeline_clouds_mask_popover");
    if is_gibs_only && egui::Popup::is_id_open(ctx, clouds_mask_popup_id) {
        egui::Popup::close_id(ctx, clouds_mask_popup_id);
    }

    let max_avail_w = (viewport_rect.width() - 16.0).max(280.0);
    let (min_pill_w, max_pill_w) = if is_gibs_only {
        let safe_cap_w = (safe_rect.width() - 16.0).max(320.0);
        let min_w = 380.0_f32.min(max_avail_w).min(safe_cap_w);
        let max_w = 620.0_f32.min(max_avail_w).max(min_w);
        (min_w, max_w)
    } else {
        let safe_cap_w = (safe_rect.width() - 16.0).max(352.0);
        let min_w = 440.0_f32.min(max_avail_w).min(safe_cap_w);
        let max_w = 920.0_f32.min(max_avail_w).max(min_w);
        (min_w, max_w)
    };
    let pill_w = (safe_rect.width() - 32.0).clamp(min_pill_w, max_pill_w);
    let wide_nav_labels = pill_w >= 560.0;
    let anchor = egui::pos2(
        safe_rect.center().x,
        viewport_rect.bottom() - SHELL_MARGIN_PT,
    );

    let shift_held = ctx.input(|i| i.modifiers.shift);
    let cmp_opt = inputs.clock.comparison();
    let cmp_active = cmp_opt.is_some();
    let editing_pre_a = cmp_active && state.compare_focus == CompareDateFocus::PreA;
    let focus_date = match (cmp_opt, state.compare_focus) {
        (Some(cmp), CompareDateFocus::PreA) => cmp.epoch_a_date(),
        (Some(cmp), CompareDateFocus::PostB) => cmp.epoch_b_date(),
        (None, _) => active_date,
    };

    // Resolve zero-dead-click prev/next pass targets once for both button state and tooltips.
    let effective_mode = if is_catalog {
        inputs.clock.mode()
    } else {
        SceneTemporalMode::SinglePass
    };
    let step_mode = if editing_pre_a {
        SceneTemporalMode::SinglePass
    } else {
        effective_mode
    };
    let step_winning = if editing_pre_a || !is_catalog {
        None
    } else {
        inputs.context.winning_center_date
    };
    let include_ineligible_step = shift_held && step_mode.is_single_pass();
    let compare_bound = cmp_opt.map(|cmp| {
        if editing_pre_a {
            CompareStepBound::StrictBefore(cmp.epoch_b_date())
        } else {
            CompareStepBound::StrictAfter(cmp.epoch_a_date())
        }
    });
    let prev_target = resolve_step_acquisition_with_bound(
        source_kind,
        step_mode,
        focus_date,
        step_winning,
        &inputs.context.ticks,
        (archive_min, archive_max),
        inputs.context.too_coarse,
        -1,
        include_ineligible_step,
        compare_bound,
    );
    let next_target = resolve_step_acquisition_with_bound(
        source_kind,
        step_mode,
        focus_date,
        step_winning,
        &inputs.context.ticks,
        (archive_min, archive_max),
        inputs.context.too_coarse,
        1,
        include_ineligible_step,
        compare_bound,
    );

    let mut hovered_tip: Option<track::HoveredTrackTip> = None;

    let area_resp = egui::Area::new(egui::Id::unique("floating_contextual_timeline"))
        .order(egui::Order::Background)
        .pivot(egui::Align2::CENTER_BOTTOM)
        .fixed_pos(anchor)
        .constrain_to(viewport_rect)
        .interactable(true)
        .show(ctx, |ui| {
            timeline_dock_frame()
                .show(ui, |ui| {
                    // `timeline_dock_frame()` adds 14 pt inner margin + 1 pt stroke per side (30 pt total).
                    let inner_w = (pill_w - 30.0).max(260.0);
                    ui.set_min_width(inner_w);
                    ui.set_max_width(inner_w);
                    ui.spacing_mut().item_spacing.y = 7.0;

                    let show_compare = inputs.context.active_temporal_layer.is_some() || cmp_active;
                    let split_secondary_row = if is_catalog {
                        inner_w < 710.0
                    } else if is_gibs_only {
                        inner_w < 460.0
                    } else {
                        false
                    };

                    let render_right_controls =
                        |ui: &mut egui::Ui,
                         actions: &mut Vec<TimelineAction>| {
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    if is_gibs_only {
                                        ui.label(
                                            egui::RichText::new("NASA GIBS VIIRS")
                                                .small()
                                                .color(theme::TEXT_MUTED),
                                        );
                                        return;
                                    }

                                    // Rightmost: Compare toggle button.
                                    if show_compare {
                                        let cmp_btn = egui::Button::new(
                                            egui::RichText::new("Compare")
                                                .small()
                                                .strong()
                                                .color(if cmp_active {
                                                    theme::TEXT_PRIMARY
                                                } else {
                                                    theme::TEXT_MUTED
                                                }),
                                        )
                                        .selected(cmp_active)
                                        .min_size(egui::vec2(66.0, ROW1_CTRL_HEIGHT_PT));
                                        if ui
                                            .add(cmp_btn)
                                            .on_hover_text(if cmp_active {
                                                "Exit Epoch A <-> B comparison"
                                            } else {
                                                "1-click Epoch A <-> B comparison (Swipe Curtain or Δ Change Map)"
                                            })
                                            .clicked()
                                        {
                                            actions.push(TimelineAction::ToggleCompare);
                                        }
                                    }

                                    // Unified `Clouds & Mask` floating upward popover trigger (pinned position!).
                                    let clouds_open =
                                        egui::Popup::is_id_open(ctx, clouds_mask_popup_id);
                                    let clouds_label = match inputs.context.max_cloud_cover {
                                        Some(cc) if inner_w >= 830.0 => {
                                            format!("☁ Clouds ≤{cc:.0}%")
                                        }
                                        Some(cc) => format!("☁ ≤{cc:.0}%"),
                                        None => "☁ Clouds & Mask".to_owned(),
                                    };
                                    let clouds_btn = egui::Button::new(
                                        egui::RichText::new(clouds_label)
                                            .small()
                                            .strong()
                                            .color(if clouds_open {
                                                BADGE_CLOUD_COLOR
                                            } else {
                                                theme::TEXT_PRIMARY
                                            }),
                                    )
                                    .selected(clouds_open)
                                    .min_size(egui::vec2(64.0, ROW1_CTRL_HEIGHT_PT));
                                    let clouds_resp = ui
                                        .add(clouds_btn)
                                        .on_hover_text("Cloud cover filter & pixel quality mask (SCL / QA)");
                                    if clouds_resp.clicked() {
                                        egui::Popup::toggle_id(ctx, clouds_mask_popup_id);
                                        ctx.request_repaint();
                                    }
                                    show_clouds_mask_popover(
                                        ctx,
                                        &clouds_resp,
                                        clouds_mask_popup_id,
                                        viewport_rect,
                                        inputs.clock,
                                        inputs.context,
                                        actions,
                                    );
                                },
                            );
                        };

                    // Row 1: Hero Neighbor Nav | [1M|3M|6M|1Y] | [Single|Cloud-Free] | Clouds & Mask | Compare
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 5.0;

                        // `◀ Prev` button
                        let prev_label = if wide_nav_labels { "◀ Prev" } else { "◀" };
                        let prev_tip = match prev_target {
                            Some(d) if editing_pre_a => {
                                format!("Previous A (Left) pass: {}  ([ or Alt+←)", d.format_iso())
                            }
                            Some(d) => {
                                format!("Previous pass: {}  ([ or Alt+←)", d.format_iso())
                            }
                            None if is_catalog && inputs.context.too_coarse && inputs.context.ticks.is_empty() => {
                                "Zoom in to load Sentinel-2 passes".to_owned()
                            }
                            None if cmp_opt.is_some_and(|c| !editing_pre_a && range_min <= c.epoch_a_date()) => {
                                "No earlier pass after A (Left)".to_owned()
                            }
                            None if is_archive && range_min > archive_min => {
                                "Shift window ◀ Earlier to load older passes".to_owned()
                            }
                            None => "At earliest discovered pass".to_owned(),
                        };
                        let prev_btn = egui::Button::new(
                            egui::RichText::new(prev_label).small().strong(),
                        )
                        .min_size(egui::vec2(
                            if wide_nav_labels { 56.0 } else { 28.0 },
                            ROW1_CTRL_HEIGHT_PT,
                        ));
                        let prev_resp = ui
                            .add_enabled(prev_target.is_some(), prev_btn)
                            .on_hover_text(&prev_tip)
                            .on_disabled_hover_text(&prev_tip);
                        if prev_resp.clicked()
                            && let Some(target) = prev_target
                        {
                            if include_ineligible_step {
                                emit_focused_date(target, inputs.clock, state.compare_focus, &mut actions);
                            } else if editing_pre_a {
                                actions.push(TimelineAction::StepEpochAAcquisition(-1));
                            } else {
                                actions.push(TimelineAction::StepAcquisition(-1));
                            }
                        }

                        // Clickable Active Date Pill (`[ YYYY-MM-DD ▾ ]` or `A: ... ▾` / `B: ... ▾`).
                        let date_pill_label = match (cmp_opt, state.compare_focus) {
                            (Some(_), CompareDateFocus::PreA) => {
                                format!("A: {} ▾", focus_date.format_iso())
                            }
                            (Some(_), CompareDateFocus::PostB) => {
                                format!("B: {} ▾", focus_date.format_iso())
                            }
                            (None, _) => format!("{} ▾", focus_date.format_iso()),
                        };
                        let picker_open = egui::Popup::is_id_open(ctx, date_picker_popup_id);
                        let date_text_color = if editing_pre_a {
                            SELECTION_ACCENT_COLOR
                        } else {
                            theme::TEXT_PRIMARY
                        };
                        let mut date_btn = egui::Button::new(
                            small_mono(&date_pill_label)
                                .strong()
                                .color(date_text_color),
                        )
                        .selected(picker_open)
                        .min_size(egui::vec2(104.0, ROW1_CTRL_HEIGHT_PT));
                        if editing_pre_a {
                            date_btn = date_btn
                                .fill(theme::ACCENT_FILL_SUBTLE)
                                .stroke(egui::Stroke::new(1.0, SELECTION_ACCENT_COLOR));
                        }
                        let mut date_tip = match (cmp_opt, state.compare_focus) {
                            (Some(_), CompareDateFocus::PreA) => {
                                format!(
                                    "Editing A (Left) ({}) — click to open calendar",
                                    focus_date.format_iso()
                                )
                            }
                            (Some(_), CompareDateFocus::PostB) => {
                                format!(
                                    "Editing B (Right) ({}) — click to open calendar",
                                    focus_date.format_iso()
                                )
                            }
                            (None, _) => "Click to open calendar date picker".to_owned(),
                        };
                        if !cmp_active
                            && !effective_mode.is_single_pass()
                            && let Some(win) = inputs.context.winning_center_date
                            && win != active_date
                        {
                            date_tip.push_str(&format!(
                                "\nShowing clearest pass: {}",
                                win.format_iso()
                            ));
                        }
                        let date_btn_resp = ui.add(date_btn).on_hover_text(date_tip);
                        if date_btn_resp.clicked() {
                            egui::Popup::toggle_id(ctx, date_picker_popup_id);
                            ctx.request_repaint();
                        }
                        show_date_calendar_popover(
                            ctx,
                            &date_btn_resp,
                            date_picker_popup_id,
                            viewport_rect,
                            inputs.clock,
                            source_kind,
                            archive_min,
                            archive_max,
                            range_min,
                            range_max,
                            &inputs.context.ticks,
                            inputs.context.max_cloud_cover,
                            state,
                            &mut actions,
                        );

                        // `Next ▶` button
                        let next_label = if wide_nav_labels { "Next ▶" } else { "▶" };
                        let next_tip = match next_target {
                            Some(d) if editing_pre_a => {
                                format!("Next A (Left) pass: {}  (] or Alt+→)", d.format_iso())
                            }
                            Some(d) => {
                                format!("Next pass: {}  (] or Alt+→)", d.format_iso())
                            }
                            None if is_catalog && inputs.context.too_coarse && inputs.context.ticks.is_empty() => {
                                "Zoom in to load Sentinel-2 passes".to_owned()
                            }
                            None if editing_pre_a
                                && cmp_opt.is_some_and(|c| range_max >= c.epoch_b_date()) =>
                            {
                                "No later pass before B (Right)".to_owned()
                            }
                            None if is_archive && range_max < archive_max => {
                                "Shift window ▶ Later to load newer passes".to_owned()
                            }
                            None => "At latest discovered pass".to_owned(),
                        };
                        let next_btn = egui::Button::new(
                            egui::RichText::new(next_label).small().strong(),
                        )
                        .min_size(egui::vec2(
                            if wide_nav_labels { 56.0 } else { 28.0 },
                            ROW1_CTRL_HEIGHT_PT,
                        ));
                        let next_resp = ui
                            .add_enabled(next_target.is_some(), next_btn)
                            .on_hover_text(&next_tip)
                            .on_disabled_hover_text(&next_tip);
                        if next_resp.clicked()
                            && let Some(target) = next_target
                        {
                            if include_ineligible_step {
                                emit_focused_date(target, inputs.clock, state.compare_focus, &mut actions);
                            } else if editing_pre_a {
                                actions.push(TimelineAction::StepEpochAAcquisition(1));
                            } else {
                                actions.push(TimelineAction::StepAcquisition(1));
                            }
                        }

                        // Inline Span Pills + Mode Toggle on wide desktop widths (fixed-left after
                        // `◀ Prev [Date ▾] Next ▶` so toggling `Showing <date>` never shifts any button).
                        if !split_secondary_row {
                            if is_archive {
                                ui.separator();
                                show_span_pills(ui, focus_date, archive_min, archive_max, state);
                            }
                            if is_catalog {
                                ui.separator();
                                show_mode_controls(
                                    ui,
                                    ctx,
                                    viewport_rect,
                                    inputs.clock,
                                    composite_window_popup_id,
                                    state,
                                    &mut actions,
                                );
                            }
                        }

                        // Subtle muted `"Showing Nov 28"` provenance cue placed in the open flex
                        // gap to the right of `Next ▶` and the fixed mode controls so toggling it
                        // on/off keeps the dock width and every Row 1 button 100% stationary.
                        if !cmp_active
                            && !split_secondary_row
                            && inner_w >= 840.0
                            && !effective_mode.is_single_pass()
                            && let Some(win) = inputs.context.winning_center_date
                            && win != active_date
                        {
                            ui.add_space(2.0);
                            ui.label(
                                egui::RichText::new(format!(
                                    "Showing {}",
                                    format_short_month_day(win)
                                ))
                                .small()
                                .color(theme::TEXT_MUTED),
                            )
                            .on_hover_text(format!(
                                "Topmost pass inside trailing composite window: {}",
                                win.format_iso()
                            ));
                        }

                        render_right_controls(ui, &mut actions);
                    });

                    // Secondary responsive row on narrow widths (`< 738 pt`) so zero controls overlap.
                    if split_secondary_row {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            if is_archive {
                                show_span_pills(ui, focus_date, archive_min, archive_max, state);
                            }
                            if is_catalog {
                                show_mode_controls(
                                    ui,
                                    ctx,
                                    viewport_rect,
                                    inputs.clock,
                                    composite_window_popup_id,
                                    state,
                                    &mut actions,
                                );
                            }
                        });
                    }

                    // Compare focus strip (only when Compare Dates is active and not GIBS-only):
                    // strictly focused on picking Date A vs Date B.
                    if !is_gibs_only
                        && let Some(cmp) = cmp_opt
                    {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            let pre_active = state.compare_focus == CompareDateFocus::PreA;
                            let post_active = state.compare_focus == CompareDateFocus::PostB;
                            if ui
                                .selectable_label(
                                    pre_active,
                                    small_mono(format!(
                                        "A (Left): {}",
                                        cmp.epoch_a_date().format_iso()
                                    )),
                                )
                                .on_hover_text(
                                    "Focus A (Left): use ◀/▶, calendar, or track below to assign Epoch A",
                                )
                                .clicked()
                            {
                                state.compare_focus = CompareDateFocus::PreA;
                                ui.ctx().request_repaint();
                            }
                            ui.label(egui::RichText::new("↔").small().color(theme::TEXT_MUTED));
                            if ui
                                .selectable_label(
                                    post_active,
                                    small_mono(format!(
                                        "B (Right): {}",
                                        cmp.epoch_b_date().format_iso()
                                    )),
                                )
                                .on_hover_text(
                                    "Focus B (Right): use ◀/▶, calendar, or track below to assign Epoch B",
                                )
                                .clicked()
                            {
                                state.compare_focus = CompareDateFocus::PostB;
                                ui.ctx().request_repaint();
                            }
                            if ui.available_width() >= 190.0 {
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            egui::RichText::new(
                                                "Click track to set A (Left) / B (Right)",
                                            )
                                            .small()
                                            .color(theme::TEXT_MUTED),
                                        );
                                    },
                                );
                            } else if ui.available_width() >= 120.0 {
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            egui::RichText::new("Click track to set A / B")
                                                .small()
                                                .color(theme::TEXT_MUTED),
                                        );
                                    },
                                );
                            }
                        });
                    }

                    // Row 2: Orbital `too_coarse` inline amber strip OR legible Pass Track.
                    if is_catalog
                        && inputs.context.too_coarse
                        && inputs.context.ticks.is_empty()
                        && let Some((layer_id, true)) = inputs.context.active_temporal_layer
                    {
                        egui::Frame::NONE
                            .fill(egui::Color32::from_rgba_unmultiplied_const(240, 185, 85, 24))
                            .stroke(egui::Stroke::new(
                                1.0,
                                egui::Color32::from_rgba_unmultiplied_const(240, 185, 85, 90),
                            ))
                            .corner_radius(theme::RADIUS_CONTROL)
                            .inner_margin(egui::Margin::symmetric(10, 5))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 8.0;
                                    ui.label(
                                        egui::RichText::new("Zoom in to load Sentinel-2 passes")
                                            .small()
                                            .strong()
                                            .color(WARN_TEXT_COLOR),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if compact_button(ui, "Zoom in")
                                                .on_hover_text(
                                                    "Fly smoothly to 10 m Sentinel-2 streaming altitude",
                                                )
                                                .clicked()
                                            {
                                                actions.push(
                                                    TimelineAction::ZoomToStreamingAltitude(
                                                        layer_id,
                                                    ),
                                                );
                                            }
                                        },
                                    );
                                });
                            });
                    } else {
                        hovered_tip = show_tick_track(
                            ui,
                            inputs.clock,
                            source_kind,
                            archive_min,
                            archive_max,
                            range_min,
                            range_max,
                            &inputs.context.ticks,
                            inputs.context.winning_center_date,
                            inputs.context.max_cloud_cover,
                            inputs.context.is_loading,
                            date_picker_popup_id,
                            state,
                            &mut actions,
                        );
                    }
                })
                .response
                .rect
        });

    let pill_rect = area_resp.inner;
    let any_popover_open = egui::Popup::is_id_open(ctx, date_picker_popup_id)
        || egui::Popup::is_id_open(ctx, composite_window_popup_id)
        || egui::Popup::is_id_open(ctx, clouds_mask_popup_id);
    if !any_popover_open && let Some(tip) = hovered_tip {
        show_tick_hover_tooltip(ctx, &tip, pill_rect, safe_rect, viewport_rect);
    }

    (actions, pill_rect)
}

#[cfg(test)]
#[path = "../timeline_tests.rs"]
mod tests;
