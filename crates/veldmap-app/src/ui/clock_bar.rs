//! Minimal bottom `SceneClock` scrubber bar (`YYYY-MM-DD` slider, `Single Pass`
//! vs `Cloud-Free` provenance toggle, `Pause / Metered` toggle, and session
//! received-bytes indicator).
//!
//! Strictly presentation-only: reads [`ClockBarInputs`] and emits
//! [`ClockBarAction`]s without importing scene/net/storage/runtime types.

use eframe::egui;
use veldmap_core::clock::{DEFAULT_COMPOSITE_WINDOW_DAYS, SceneClock, SceneTemporalMode, UtcDate};

use crate::format::format_bytes;

use super::WARN_TEXT_COLOR;

/// Fixed height (in logical points) of the single-row bottom clock scrubber bar.
pub(crate) const CLOCK_BAR_HEIGHT_PT: f32 = 26.0;

/// Read-only inputs for [`show_clock_bar`].
pub(crate) struct ClockBarInputs {
    pub(crate) clock: SceneClock,
    pub(crate) date_range: (UtcDate, UtcDate),
    pub(crate) received_bytes: u64,
    pub(crate) offline_mode: bool,
    pub(crate) offline_locked: bool,
}

/// User intents emitted by [`show_clock_bar`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClockBarAction {
    SetDate(UtcDate),
    StepDays(i64),
    SetMode(SceneTemporalMode),
    ToggleCompare,
    SetAutoStreamPaused(bool),
}

/// Render the slim single-row `SceneClock` scrubber and `Pause / Metered` bar
/// docked directly above the GIS status bar.
pub(crate) fn show_clock_bar(ui: &mut egui::Ui, inputs: ClockBarInputs) -> Vec<ClockBarAction> {
    let mut actions = Vec::new();
    let active_date = inputs.clock.active_date();
    let (range_min, range_max) = if inputs.date_range.0 <= inputs.date_range.1 {
        inputs.date_range
    } else {
        (inputs.date_range.1, inputs.date_range.0)
    };
    let span_days = range_max.days_since(range_min).max(1);
    let current_offset = active_date
        .clamp_range(range_min, range_max)
        .days_since(range_min)
        .clamp(0, span_days);

    let frame = egui::Frame::side_top_panel(ui.style()).inner_margin(egui::Margin::symmetric(8, 2));
    egui::Panel::bottom("scene_clock_bar")
        .frame(frame)
        .exact_size(CLOCK_BAR_HEIGHT_PT)
        .show(ui, |ui| {
            ui.set_clip_rect(ui.max_rect());
            let (left_actions, right_action) = egui::Sides::new()
                .shrink_left()
                .height(ui.available_height())
                .show(
                    ui,
                    |ui| {
                        let mut left = Vec::new();
                        ui.spacing_mut().item_spacing.x = 6.0;
                        if ui
                            .small_button("◀")
                            .on_hover_text("Previous day (-1 day)")
                            .clicked()
                        {
                            left.push(ClockBarAction::StepDays(-1));
                        }
                        ui.monospace(active_date.format_iso()).on_hover_text(
                            "Global SceneClock UTC date (syncs NASA GIBS & dated timelines)",
                        );
                        if ui
                            .small_button("▶")
                            .on_hover_text("Next day (+1 day)")
                            .clicked()
                        {
                            left.push(ClockBarAction::StepDays(1));
                        }

                        let mut slider_val = current_offset;
                        let slider_w = (ui.available_width() - 180.0).clamp(90.0, 260.0);
                        ui.spacing_mut().slider_width = slider_w;
                        let resp = ui
                            .add(
                                egui::Slider::new(&mut slider_val, 0..=span_days)
                                    .show_value(false),
                            )
                            .on_hover_text(format!(
                                "Scrub UTC date ({} .. {})",
                                range_min.format_iso(),
                                range_max.format_iso()
                            ));
                        if resp.changed() && slider_val != current_offset {
                            left.push(ClockBarAction::SetDate(range_min.add_days(slider_val)));
                        }

                        let (mode_label, next_mode, mode_tip) = match inputs.clock.mode() {
                            SceneTemporalMode::SinglePass => (
                                "Single Pass",
                                SceneTemporalMode::cloud_free_composite(
                                    DEFAULT_COMPOSITE_WINDOW_DAYS,
                                ),
                                "Single-pass provenance (click to switch to 14-day Cloud-Free Composite mode)",
                            ),
                            SceneTemporalMode::CloudFreeComposite { window_days } => (
                                if window_days == DEFAULT_COMPOSITE_WINDOW_DAYS {
                                    "Cloud-Free · 14d"
                                } else {
                                    "Cloud-Free"
                                },
                                SceneTemporalMode::SinglePass,
                                "Trailing cloud-free composite mode (click to switch back to Single Pass)",
                            ),
                        };
                        if ui.small_button(mode_label).on_hover_text(mode_tip).clicked() {
                            left.push(ClockBarAction::SetMode(next_mode));
                        }
                        let cmp_active = inputs.clock.comparison().is_some();
                        let cmp_label = if let Some(cmp) = inputs.clock.comparison() {
                            format!(
                                "A↔B: {} / {}",
                                cmp.epoch_a_date().format_iso(),
                                cmp.epoch_b_date().format_iso()
                            )
                        } else {
                            "Compare A↔B".to_owned()
                        };
                        if ui
                            .selectable_label(cmp_active, egui::RichText::new(cmp_label).small())
                            .on_hover_text(if cmp_active {
                                "Clear pinned Epoch A <-> B comparison on SceneClock"
                            } else {
                                "Pin an Epoch A <-> B comparison (active date vs 30 days prior) for live mosaics"
                            })
                            .clicked()
                        {
                            left.push(ClockBarAction::ToggleCompare);
                        }
                        left
                    },
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        let rx_label = format_bytes(inputs.received_bytes);
                        ui.label(egui::RichText::new(rx_label).small().weak())
                            .on_hover_text("HTTP payload bytes received this session");

                        let paused = inputs.clock.auto_stream_paused();
                        let pause_text = if inputs.offline_locked {
                            egui::RichText::new("Air-gapped").small().color(WARN_TEXT_COLOR)
                        } else if paused {
                            egui::RichText::new("Paused (Metered)")
                                .small()
                                .strong()
                                .color(WARN_TEXT_COLOR)
                        } else if inputs.offline_mode {
                            egui::RichText::new("Pause / Metered").small().weak()
                        } else {
                            egui::RichText::new("Pause / Metered").small()
                        };
                        let btn = ui
                            .add_enabled(
                                !inputs.offline_locked,
                                egui::Button::new(pause_text).small(),
                            )
                            .on_hover_text(if inputs.offline_locked {
                                "Networking disabled by --offline / VELDMAP_OFFLINE"
                            } else if paused {
                                "Live streaming paused for metered connections (serving warm local caches; click to resume)"
                            } else {
                                "Pause background live streaming for metered connections while keeping warm caches active"
                            });
                        btn.clicked()
                            .then_some(ClockBarAction::SetAutoStreamPaused(!paused))
                    },
                );
            actions.extend(left_actions);
            if let Some(act) = right_action {
                actions.push(act);
            }
        });

    actions
}
