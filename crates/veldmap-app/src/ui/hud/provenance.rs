//! Slim Top-Left **Provenance Pill** shown ONLY when an active analytical
//! raster, band math, DEM, timeline, or live catalog mosaic is visible (hidden
//! on static basemaps).
//!
//! Strictly presentation-only: reads [`LayerSummary`] and viewport GSD, and
//! shifts cleanly below `mode_pill_rect` whenever horizontal clearance is tight.

use eframe::egui;
use veldmap_core::clock::{SceneTemporalMode, UtcDate};

use crate::format::{format_resolution, format_source_pixel_size};
use crate::layers::{
    CatalogMosaicCompareMode, DiscoveredTick, LayerId, LayerSummary, LayerSummaryKind,
    TimelineCompareMode,
};
use crate::ui::layers::catalog_mosaic::{catalog_too_coarse_reason, catalog_too_coarse_tooltip};
use crate::ui::theme;
use crate::ui::widgets::{compact_button, floating_pill_frame};
use crate::ui::{BADGE_RECIPE_COLOR, WARN_TEXT_COLOR};

/// Interactive action emitted by the Top-Left **Provenance Pill**.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProvenancePillAction {
    /// Smoothly fly camera down to streaming altitude for a `too_coarse` layer.
    ZoomInToLayer(LayerId),
    /// Jump `SceneClock` to the nearest discovered clear acquisition pass.
    JumpToDate(UtcDate),
}

/// Pure provenance message projected for the active analytical raster layer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProvenancePillMessage {
    pub(crate) primary: String,
    pub(crate) lens_badge: Option<String>,
    pub(crate) scale_hint: Option<String>,
    pub(crate) is_warn: bool,
    pub(crate) tooltip: String,
    pub(crate) inline_action: Option<(String, ProvenancePillAction)>,
}

/// Find the nearest discovered clear acquisition date to `target` from
/// `ticks` (`(date, cloud_cover)`), preferring passes with cloud cover
/// `<= max_cloud_cover.min(30%)` (then `<= max_cloud_cover`, then clearest
/// overall `< 95%`).
fn find_nearest_clear_tick(
    target: UtcDate,
    max_cloud_cover: f32,
    ticks: &[DiscoveredTick],
) -> Option<UtcDate> {
    if ticks.is_empty() {
        return None;
    }
    let threshold = max_cloud_cover.clamp(0.0, 100.0);
    let very_clear_limit = threshold.min(30.0);
    let pick_nearest = |iter: Vec<UtcDate>| -> Option<UtcDate> {
        iter.into_iter().min_by_key(|&d| {
            let diff = d.days_since(target).unsigned_abs();
            let same_day = u8::from(d == target);
            (same_day, diff, u8::from(d > target))
        })
    };

    let very_clear: Vec<UtcDate> = ticks
        .iter()
        .filter(|t| {
            t.date != target
                && t.cloud_cover
                    .is_some_and(|c| c.is_finite() && c <= very_clear_limit)
        })
        .map(|t| t.date)
        .collect();
    if let Some(best) = pick_nearest(very_clear) {
        return Some(best);
    }

    let acceptable: Vec<UtcDate> = ticks
        .iter()
        .filter(|t| {
            t.date != target
                && t.cloud_cover
                    .is_some_and(|c| c.is_finite() && c <= threshold)
        })
        .map(|t| t.date)
        .collect();
    if let Some(best) = pick_nearest(acceptable) {
        return Some(best);
    }

    // Fallback: clearest tick on a different day (or any finite-cloud tick < 95%).
    ticks
        .iter()
        .filter(|t| t.date != target && t.cloud_cover.is_none_or(|c| c.is_finite() && c < 95.0))
        .min_by(|a, b| {
            let ca_v = a.cloud_cover.unwrap_or(50.0);
            let cb_v = b.cloud_cover.unwrap_or(50.0);
            let dist_a = a.date.days_since(target).unsigned_abs();
            let dist_b = b.date.days_since(target).unsigned_abs();
            ca_v.total_cmp(&cb_v).then_with(|| dist_a.cmp(&dist_b))
        })
        .map(|t| t.date)
}

/// Derive a concise provenance summary for the topmost visible analytical
/// imagery/raster layer, returning `None` when only a static basemap (or
/// terrain drape alone) is active.
pub(crate) fn format_provenance_pill(
    viewport_mpp: f64,
    layers: &[LayerSummary],
) -> Option<ProvenancePillMessage> {
    let topmost_imagery = layers.iter().rev().find(|layer| {
        if !layer.visible {
            return false;
        }
        !matches!(
            &layer.kind,
            LayerSummaryKind::DemMosaic(dm) if dm.terrain_drape
        )
    })?;

    match &topmost_imagery.kind {
        LayerSummaryKind::CatalogMosaic(cm) => {
            let lens_label = cm.lens.label();
            let effective_mpp = if cm.viewport_mpp.is_finite() && cm.viewport_mpp > 0.0 {
                cm.viewport_mpp
            } else {
                viewport_mpp
            };
            if cm.too_coarse {
                return Some(ProvenancePillMessage {
                    primary: catalog_too_coarse_reason(
                        effective_mpp,
                        cm.required_mpp,
                        cm.visible_mgrs_count,
                        cm.max_tiles,
                    )
                    .to_owned(),
                    lens_badge: None,
                    scale_hint: None,
                    is_warn: true,
                    tooltip: catalog_too_coarse_tooltip(
                        effective_mpp,
                        cm.required_mpp,
                        cm.visible_mgrs_count,
                        cm.max_tiles,
                    ),
                    inline_action: Some((
                        "Zoom in".to_owned(),
                        ProvenancePillAction::ZoomInToLayer(topmost_imagery.id),
                    )),
                });
            }
            let is_comparing =
                cm.has_clock_comparison && !matches!(cm.compare, CatalogMosaicCompareMode::Single);
            if is_comparing {
                return None;
            }
            if cm.no_clear_imagery {
                let target_date = UtcDate::parse_iso(&cm.epoch_b_date);
                let nearest_clear = target_date.and_then(|t| {
                    find_nearest_clear_tick(t, cm.max_cloud_cover, &cm.discovered_ticks)
                });
                let inline_action = nearest_clear.map(|d| {
                    (
                        "Nearest clear pass".to_owned(),
                        ProvenancePillAction::JumpToDate(d),
                    )
                });
                let is_no_pass_on_date = cm.temporal_mode.is_single_pass()
                    && cm.visible_open_scenes == 0
                    && cm.winning_center_date.is_none();
                let primary = if is_no_pass_on_date {
                    "No pass on this date".to_owned()
                } else {
                    "No clear imagery on this date".to_owned()
                };
                let tooltip = match nearest_clear {
                    Some(d) if is_no_pass_on_date => format!(
                        "No Sentinel-2 pass acquired on {} over the viewport (nearest clear pass: {}).",
                        cm.epoch_b_date,
                        d.format_iso()
                    ),
                    Some(d) => format!(
                        "No cloud-free Sentinel-2 pass covers the viewport on {} (nearest clear pass: {}).",
                        cm.epoch_b_date,
                        d.format_iso()
                    ),
                    None if is_no_pass_on_date => format!(
                        "No Sentinel-2 pass acquired on {} over the viewport. Pick an acquisition tick or switch to Cloud-Free composite.",
                        cm.epoch_b_date
                    ),
                    None => format!(
                        "No cloud-free Sentinel-2 pass covers the viewport on {}. Try widening the date window or increasing Max cloud.",
                        cm.epoch_b_date
                    ),
                };
                return Some(ProvenancePillMessage {
                    primary,
                    lens_badge: None,
                    scale_hint: None,
                    is_warn: true,
                    tooltip,
                    inline_action,
                });
            }
            let date_str = cm
                .winning_center_date
                .map(UtcDate::format_iso)
                .unwrap_or_else(|| cm.epoch_b_date.clone());
            let primary = match cm.temporal_mode {
                SceneTemporalMode::SinglePass => format!("10 m Sentinel-2 · {date_str}"),
                SceneTemporalMode::CloudFreeComposite { window_days } => {
                    if let Some(winning) = cm.winning_center_date {
                        format!(
                            "Cloud-Free {window_days}d · latest {}",
                            winning.format_iso()
                        )
                    } else {
                        format!("Cloud-Free {window_days}d · {}", cm.epoch_b_date)
                    }
                }
            };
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
                    "Active Sentinel-2 L2A live mosaic ({} open scene(s) across {} MGRS tile(s), target {}).",
                    cm.visible_open_scenes, cm.visible_mgrs_count, cm.epoch_b_date
                )
            };
            Some(ProvenancePillMessage {
                primary,
                lens_badge,
                scale_hint,
                is_warn: scale_mismatch,
                tooltip,
                inline_action: None,
            })
        }
        LayerSummaryKind::SingleRaster(single) => {
            let gsd = topmost_imagery
                .source_pixel_size_m
                .map(|(mx, my)| format_source_pixel_size(mx, my))
                .unwrap_or_else(|| "Local".to_owned());
            let lens_badge = single.local_lens.active_recipe_label.clone();
            Some(ProvenancePillMessage {
                primary: format!("{gsd} · {}", topmost_imagery.name),
                lens_badge,
                scale_hint: None,
                is_warn: false,
                tooltip: format!("Local raster '{}' ({gsd})", topmost_imagery.name),
                inline_action: None,
            })
        }
        LayerSummaryKind::BandMath(bm) => {
            let gsd = topmost_imagery
                .source_pixel_size_m
                .map(|(mx, my)| format_source_pixel_size(mx, my))
                .unwrap_or_else(|| "Composite".to_owned());
            Some(ProvenancePillMessage {
                primary: format!("{gsd} · {}", topmost_imagery.name),
                lens_badge: Some(bm.recipe_label.clone()),
                scale_hint: None,
                is_warn: false,
                tooltip: format!("Band Math '{}' ({})", topmost_imagery.name, bm.recipe_label),
                inline_action: None,
            })
        }
        LayerSummaryKind::Timeline(tl) => {
            if !matches!(tl.compare, TimelineCompareMode::Single) {
                return None;
            }
            let date_b = tl
                .epochs
                .get(tl.active_idx)
                .map(|e| e.date_label.as_str())
                .unwrap_or("Timeline");
            let gsd = topmost_imagery
                .source_pixel_size_m
                .map(|(mx, my)| format_source_pixel_size(mx, my))
                .unwrap_or_else(|| "Timeline".to_owned());
            let primary = format!("{gsd} · {date_b}");
            let tooltip = format!(
                "Timeline '{}' · active epoch {date_b}",
                topmost_imagery.name
            );
            Some(ProvenancePillMessage {
                primary,
                lens_badge: tl.band_math.as_ref().map(|bm| bm.recipe_label.clone()),
                scale_hint: None,
                is_warn: false,
                tooltip,
                inline_action: None,
            })
        }
        LayerSummaryKind::DemMosaic(dm) => {
            let primary = if dm.too_coarse {
                "Zoom in closer to stream 30 m COP-DEM".to_owned()
            } else {
                "30 m COP-DEM GLO-30".to_owned()
            };
            let inline_action = dm.too_coarse.then(|| {
                (
                    "Zoom in".to_owned(),
                    ProvenancePillAction::ZoomInToLayer(topmost_imagery.id),
                )
            });
            Some(ProvenancePillMessage {
                primary,
                lens_badge: (!dm.too_coarse).then(|| dm.relief.mode.label().to_owned()),
                scale_hint: None,
                is_warn: dm.too_coarse,
                tooltip: format!(
                    "COP-DEM GLO-30 global terrain mosaic ({} open geocells).",
                    dm.open_geocells
                ),
                inline_action,
            })
        }
    }
}

/// Render the slim Top-Left **Provenance Pill** (`Order::Background` +
/// `.interactable(true)`) ONLY when an active analytical raster/mosaic is
/// visible. Shifts cleanly below `mode_pill_rect.bottom() + 6` whenever the
/// pill would otherwise come within `8 pt` of `mode_pill_rect.left()`.
pub(crate) fn show_provenance_pill(
    ctx: &egui::Context,
    viewport_rect: egui::Rect,
    safe_rect: egui::Rect,
    mode_pill_rect: Option<egui::Rect>,
    viewport_mpp: f64,
    layers: &[LayerSummary],
) -> (Option<egui::Rect>, Option<ProvenancePillAction>) {
    let Some(msg) = format_provenance_pill(viewport_mpp, layers) else {
        return (None, None);
    };
    if safe_rect.width() < 120.0 {
        return (None, None);
    }

    let area_id = egui::Id::unique("provenance_hud_pill");
    let width_mem_id = area_id.with("last_w");
    let estimated_w = ctx
        .data(|d| d.get_temp::<f32>(width_mem_id))
        .unwrap_or_else(|| {
            let chars = msg.primary.chars().count()
                + msg.lens_badge.as_ref().map_or(0, |s| s.chars().count() + 3)
                + msg.scale_hint.as_ref().map_or(0, |s| s.chars().count() + 3)
                + msg
                    .inline_action
                    .as_ref()
                    .map_or(0, |(lbl, _)| lbl.chars().count() + 5);
            (chars as f32 * 6.4 + 24.0).clamp(110.0, 440.0)
        });

    let anchor_x = safe_rect.left() + 10.0;
    let default_y = viewport_rect.top() + 54.0;
    let anchor_y = match mode_pill_rect {
        Some(mp) if anchor_x + estimated_w + 8.0 > mp.left() => mp.bottom() + 6.0,
        _ => default_y,
    };
    let max_width = (safe_rect.right() - anchor_x - 10.0).clamp(120.0, 480.0);
    let mut emitted_action = None;

    let area_resp = egui::Area::new(area_id)
        .order(egui::Order::Background)
        .fixed_pos(egui::pos2(anchor_x, anchor_y))
        .constrain_to(viewport_rect)
        .interactable(true)
        .show(ctx, |ui| {
            ui.set_max_width(max_width);
            floating_pill_frame()
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        let primary_color = if msg.is_warn {
                            WARN_TEXT_COLOR
                        } else {
                            theme::TEXT_PRIMARY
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
                            ui.label(egui::RichText::new(hint).small().color(WARN_TEXT_COLOR))
                                .on_hover_text(&msg.tooltip);
                        }
                        if let Some((btn_label, action)) = &msg.inline_action
                            && compact_button(ui, btn_label)
                                .on_hover_text(&msg.tooltip)
                                .clicked()
                        {
                            emitted_action = Some(*action);
                        }
                    });
                })
                .response
                .rect
        });

    let rect = area_resp.inner;
    if anchor_y == default_y
        && mode_pill_rect.is_some_and(|mp| anchor_x + rect.width() + 8.0 > mp.left())
    {
        ctx.request_repaint();
    }
    ctx.data_mut(|d| d.insert_temp(width_mem_id, rect.width()));
    (Some(rect), emitted_action)
}
