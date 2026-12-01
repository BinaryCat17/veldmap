//! Floating viewport **Resolution / Metered HUD Pill** anchored in the
//! top-left corner of the globe viewport.
//!
//! Strictly presentation-only: reads [`ResolutionHudInputs`] and emits a
//! [`TimelineRibbonAction::SetAutoStreamPaused`] intent without importing
//! scene/net/storage/runtime types.

use eframe::egui;
use veldmap_core::clock::UtcDate;

use crate::format::{format_bytes, format_resolution, format_source_pixel_size};
use crate::layers::{LayerSummary, LayerSummaryKind};

use super::hud::{HUD_BORDER_STRONG, HUD_INK_PRIMARY, HUD_PANEL_BG};
use super::timeline_ribbon::TimelineRibbonAction;
use super::{BADGE_RECIPE_COLOR, WARN_TEXT_COLOR};

/// Pure status text projected for the floating Resolution / Metered HUD pill.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ResolutionHudMessage {
    pub(crate) primary: String,
    pub(crate) lens_badge: Option<String>,
    pub(crate) scale_hint: Option<String>,
    pub(crate) is_warn: bool,
    pub(crate) tooltip: String,
}

/// Derive the viewport Resolution HUD label, optional analytical lens badge,
/// and scale-mismatch warning (< 1 m/px over Sentinel-2) purely from viewport
/// GSD and loaded layer summaries.
pub(crate) fn format_resolution_hud(
    viewport_mpp: f64,
    layers: &[LayerSummary],
    basemap_label: &str,
) -> ResolutionHudMessage {
    // Find the topmost visible non-drape analytical/imagery layer so a local
    // high-resolution orthophoto stacked above Sentinel-2 suppresses the
    // Sentinel-2 scale-mismatch hint.
    let topmost_imagery = layers.iter().rev().find(|layer| {
        if !layer.visible {
            return false;
        }
        !matches!(
            &layer.kind,
            LayerSummaryKind::DemMosaic(dm) if dm.terrain_drape
        )
    });

    if let Some(layer) = topmost_imagery {
        match &layer.kind {
            LayerSummaryKind::CatalogMosaic(cm) => {
                let lens_label = cm.lens.label();
                if cm.too_coarse {
                    return ResolutionHudMessage {
                        primary: format!("Zoom in to stream 10 m {lens_label}"),
                        lens_badge: None,
                        scale_hint: None,
                        is_warn: true,
                        tooltip: format!(
                            "Live Sentinel-2 L2A streams at ≤{:.0} m/px and ≤{} visible MGRS tiles (currently {} tiles).",
                            cm.required_mpp, cm.max_tiles, cm.visible_mgrs_count
                        ),
                    };
                }
                let date_str = cm
                    .winning_center_date
                    .map(UtcDate::format_iso)
                    .unwrap_or_else(|| cm.epoch_b_date.clone());
                let primary = format!("10 m Sentinel-2 · {date_str}");
                let lens_badge = cm.lens.is_analytical().then_some(lens_label);
                let scale_mismatch =
                    viewport_mpp.is_finite() && viewport_mpp > 0.0 && viewport_mpp < 1.0;
                let scale_hint = scale_mismatch.then(|| "10 m native (<1 m/px)".to_owned());
                let tooltip = if scale_mismatch {
                    format!(
                        "Zoomed below 1 m/px ({}) over 10 m Sentinel-2 imagery; load a local orthophoto for sub-metre detail.",
                        format_resolution(viewport_mpp)
                    )
                } else {
                    format!(
                        "Active Sentinel-2 L2A live mosaic ({} open scene(s) across {} MGRS tile(s)).",
                        cm.visible_open_scenes, cm.visible_mgrs_count
                    )
                };
                return ResolutionHudMessage {
                    primary,
                    lens_badge,
                    scale_hint,
                    is_warn: scale_mismatch,
                    tooltip,
                };
            }
            LayerSummaryKind::SingleRaster(single) => {
                let gsd = layer
                    .source_pixel_size_m
                    .map(|(mx, my)| format_source_pixel_size(mx, my))
                    .unwrap_or_else(|| "Local".to_owned());
                let lens_badge = single.local_lens.active_recipe_label.clone();
                return ResolutionHudMessage {
                    primary: format!("{gsd} · {}", layer.name),
                    lens_badge,
                    scale_hint: None,
                    is_warn: false,
                    tooltip: format!("Local raster '{}' ({gsd})", layer.name),
                };
            }
            LayerSummaryKind::BandMath(bm) => {
                let gsd = layer
                    .source_pixel_size_m
                    .map(|(mx, my)| format_source_pixel_size(mx, my))
                    .unwrap_or_else(|| "Composite".to_owned());
                return ResolutionHudMessage {
                    primary: format!("{gsd} · {}", layer.name),
                    lens_badge: Some(bm.recipe_label.clone()),
                    scale_hint: None,
                    is_warn: false,
                    tooltip: format!("Band Math '{}' ({})", layer.name, bm.recipe_label),
                };
            }
            LayerSummaryKind::Timeline(tl) => {
                let date = tl
                    .epochs
                    .get(tl.active_idx)
                    .map(|e| e.date_label.as_str())
                    .unwrap_or("Timeline");
                let gsd = layer
                    .source_pixel_size_m
                    .map(|(mx, my)| format_source_pixel_size(mx, my))
                    .unwrap_or_else(|| "Timeline".to_owned());
                return ResolutionHudMessage {
                    primary: format!("{gsd} · {date}"),
                    lens_badge: tl.band_math.as_ref().map(|bm| bm.recipe_label.clone()),
                    scale_hint: None,
                    is_warn: false,
                    tooltip: format!("Timeline '{}' · active epoch {date}", layer.name),
                };
            }
            LayerSummaryKind::DemMosaic(dm) => {
                let primary = if dm.too_coarse {
                    "Zoom in to stream 30 m COP-DEM".to_owned()
                } else {
                    "30 m COP-DEM GLO-30".to_owned()
                };
                return ResolutionHudMessage {
                    primary,
                    lens_badge: Some(dm.relief.mode.label().to_owned()),
                    scale_hint: None,
                    is_warn: dm.too_coarse,
                    tooltip: format!(
                        "COP-DEM GLO-30 global terrain mosaic ({} open geocells).",
                        dm.open_geocells
                    ),
                };
            }
        }
    }

    let gsd_text = if viewport_mpp.is_finite() && viewport_mpp > 0.0 {
        format_resolution(viewport_mpp)
    } else {
        "Global".to_owned()
    };
    ResolutionHudMessage {
        primary: format!("{basemap_label} · {gsd_text}"),
        lens_badge: None,
        scale_hint: None,
        is_warn: false,
        tooltip: format!("Active basemap: {basemap_label} (viewport GSD {gsd_text})"),
    }
}

/// Read-only inputs for [`show_resolution_metered_hud`].
pub(crate) struct ResolutionHudInputs<'a> {
    pub(crate) viewport_mpp: f64,
    pub(crate) layers: &'a [LayerSummary],
    pub(crate) basemap_label: &'a str,
    pub(crate) auto_stream_paused: bool,
    pub(crate) offline_mode: bool,
    pub(crate) offline_locked: bool,
    pub(crate) received_bytes: u64,
    pub(crate) swipe_active: bool,
}

/// Render the floating viewport **Resolution / Metered HUD pill** anchored in
/// the top-left corner of `viewport_rect` (shifting below the Swipe controls
/// bar on narrow viewports so HUD overlays never overlap).
///
/// Returns `(optional_action, hud_rect)` so `ViewportInteraction` blocks globe
/// clicks beneath the pill.
pub(crate) fn show_resolution_metered_hud(
    ctx: &egui::Context,
    viewport_rect: egui::Rect,
    inputs: ResolutionHudInputs<'_>,
) -> (Option<TimelineRibbonAction>, egui::Rect) {
    let msg = format_resolution_hud(inputs.viewport_mpp, inputs.layers, inputs.basemap_label);
    let mut action = None;

    let top_offset = if inputs.swipe_active && viewport_rect.width() < 920.0 {
        50.0
    } else {
        12.0
    };
    let anchor = egui::pos2(
        viewport_rect.left() + 12.0,
        viewport_rect.top() + top_offset,
    );
    let max_width = (viewport_rect.width() - 92.0).max(180.0);

    let area_resp = egui::Area::new(egui::Id::unique("resolution_metered_hud_pill"))
        .order(egui::Order::Background)
        .fixed_pos(anchor)
        .constrain_to(viewport_rect)
        .interactable(true)
        .show(ctx, |ui| {
            ui.set_max_width(max_width);
            let frame = egui::Frame::NONE
                .fill(HUD_PANEL_BG)
                .stroke(egui::Stroke::new(1.0, HUD_BORDER_STRONG))
                .corner_radius(6.0)
                .inner_margin(egui::Margin::symmetric(8, 4));
            frame
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        let primary_color = if msg.is_warn {
                            WARN_TEXT_COLOR
                        } else {
                            HUD_INK_PRIMARY
                        };
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(&msg.primary)
                                    .small()
                                    .strong()
                                    .color(primary_color),
                            )
                            .truncate(),
                        )
                        .on_hover_text(&msg.tooltip);

                        if let Some(badge) = &msg.lens_badge {
                            ui.label(
                                egui::RichText::new(badge)
                                    .small()
                                    .strong()
                                    .color(BADGE_RECIPE_COLOR),
                            );
                        }
                        if let Some(hint) = &msg.scale_hint {
                            ui.label(
                                egui::RichText::new(hint)
                                    .small()
                                    .color(WARN_TEXT_COLOR),
                            )
                            .on_hover_text(&msg.tooltip);
                        }

                        ui.separator();

                        let rx_label = format_bytes(inputs.received_bytes);
                        ui.label(
                            egui::RichText::new(rx_label)
                                .small()
                                .monospace()
                                .color(HUD_INK_PRIMARY.gamma_multiply(0.8)),
                        )
                        .on_hover_text("HTTP payload bytes received this session");

                        let paused = inputs.auto_stream_paused;
                        let pause_text = if inputs.offline_locked {
                            egui::RichText::new("Air-gapped")
                                .small()
                                .color(WARN_TEXT_COLOR)
                        } else if paused {
                            egui::RichText::new("Paused (Metered)")
                                .small()
                                .strong()
                                .color(WARN_TEXT_COLOR)
                        } else if inputs.offline_mode {
                            egui::RichText::new("Pause / Metered").small().weak()
                        } else {
                            egui::RichText::new("Pause / Metered")
                                .small()
                                .color(HUD_INK_PRIMARY)
                        };
                        let btn = ui
                            .add_enabled(
                                !inputs.offline_locked,
                                egui::Button::new(pause_text).small(),
                            )
                            .on_hover_text(if inputs.offline_locked {
                                "Networking disabled by --offline / VELDMAP_OFFLINE"
                            } else if paused {
                                "Background auto-streaming paused (Metered); serving warm local caches while explicit STAC search, geocode, and Click-to-Inspect remain available. Click to resume."
                            } else {
                                "Pause background live streaming for metered connections while keeping warm caches and explicit user actions active"
                            });
                        if btn.clicked() {
                            action = Some(TimelineRibbonAction::SetAutoStreamPaused(!paused));
                        }
                    });
                })
                .response
                .rect
        });

    (action, area_resp.inner)
}
