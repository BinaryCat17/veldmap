//! Slim Top-Left **Provenance Pill** shown ONLY when an active analytical
//! raster, band math, DEM, timeline, or live catalog mosaic is visible (hidden
//! on static basemaps).
//!
//! Strictly presentation-only: reads [`LayerSummary`] and viewport GSD, and
//! shifts cleanly below `mode_pill_rect` whenever horizontal clearance is tight.

use eframe::egui;
use veldmap_core::clock::UtcDate;

use crate::format::{format_resolution, format_source_pixel_size};
use crate::layers::{
    CatalogMosaicCompareMode, LayerSummary, LayerSummaryKind, TimelineCompareMode,
};
use crate::ui::theme;
use crate::ui::widgets::floating_pill_frame;
use crate::ui::{BADGE_RECIPE_COLOR, WARN_TEXT_COLOR};

/// Pure provenance message projected for the active analytical raster layer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProvenancePillMessage {
    pub(crate) primary: String,
    pub(crate) lens_badge: Option<String>,
    pub(crate) scale_hint: Option<String>,
    pub(crate) is_warn: bool,
    pub(crate) tooltip: String,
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
            if cm.too_coarse {
                return Some(ProvenancePillMessage {
                    primary: format!("Zoom in to stream 10 m {lens_label}"),
                    lens_badge: None,
                    scale_hint: None,
                    is_warn: true,
                    tooltip: format!(
                        "Live Sentinel-2 L2A streams at ≤{:.0} m/px and ≤{} visible MGRS tiles (currently {} tiles).",
                        cm.required_mpp, cm.max_tiles, cm.visible_mgrs_count
                    ),
                });
            }
            let is_comparing =
                cm.has_clock_comparison && !matches!(cm.compare, CatalogMosaicCompareMode::Single);
            let date_str = cm
                .winning_center_date
                .map(UtcDate::format_iso)
                .unwrap_or_else(|| cm.epoch_b_date.clone());
            let primary = if is_comparing && let Some(ref date_a) = cm.epoch_a_date {
                format!("Compare A↔B · {date_a} vs {}", cm.epoch_b_date)
            } else {
                format!("10 m Sentinel-2 · {date_str}")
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
            } else if is_comparing && let Some(ref date_a) = cm.epoch_a_date {
                format!(
                    "Active Sentinel-2 L2A dual-epoch comparison ({date_a} vs {}, {} open scene(s) across {} MGRS tile(s)).",
                    cm.epoch_b_date, cm.visible_open_scenes, cm.visible_mgrs_count
                )
            } else {
                format!(
                    "Active Sentinel-2 L2A live mosaic ({} open scene(s) across {} MGRS tile(s)).",
                    cm.visible_open_scenes, cm.visible_mgrs_count
                )
            };
            Some(ProvenancePillMessage {
                primary,
                lens_badge,
                scale_hint,
                is_warn: scale_mismatch,
                tooltip,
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
            })
        }
        LayerSummaryKind::Timeline(tl) => {
            let date_b = tl
                .epochs
                .get(tl.active_idx)
                .map(|e| e.date_label.as_str())
                .unwrap_or("Timeline");
            let gsd = topmost_imagery
                .source_pixel_size_m
                .map(|(mx, my)| format_source_pixel_size(mx, my))
                .unwrap_or_else(|| "Timeline".to_owned());
            let is_comparing = !matches!(tl.compare, TimelineCompareMode::Single);
            let (primary, tooltip) = if is_comparing
                && let Some(ref_idx) = tl.compare.ref_idx()
                && let Some(ep_a) = tl.epochs.get(ref_idx)
            {
                (
                    format!("Compare A↔B · {} vs {date_b}", ep_a.date_label),
                    format!(
                        "Timeline '{}' · comparing {} vs {date_b}",
                        topmost_imagery.name, ep_a.date_label
                    ),
                )
            } else {
                (
                    format!("{gsd} · {date_b}"),
                    format!(
                        "Timeline '{}' · active epoch {date_b}",
                        topmost_imagery.name
                    ),
                )
            };
            Some(ProvenancePillMessage {
                primary,
                lens_badge: tl.band_math.as_ref().map(|bm| bm.recipe_label.clone()),
                scale_hint: None,
                is_warn: false,
                tooltip,
            })
        }
        LayerSummaryKind::DemMosaic(dm) => {
            let primary = if dm.too_coarse {
                "Zoom in to stream 30 m COP-DEM".to_owned()
            } else {
                "30 m COP-DEM GLO-30".to_owned()
            };
            Some(ProvenancePillMessage {
                primary,
                lens_badge: Some(dm.relief.mode.label().to_owned()),
                scale_hint: None,
                is_warn: dm.too_coarse,
                tooltip: format!(
                    "COP-DEM GLO-30 global terrain mosaic ({} open geocells).",
                    dm.open_geocells
                ),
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
) -> Option<egui::Rect> {
    let msg = format_provenance_pill(viewport_mpp, layers)?;
    if safe_rect.width() < 120.0 {
        return None;
    }

    let area_id = egui::Id::unique("provenance_hud_pill");
    let width_mem_id = area_id.with("last_w");
    let estimated_w = ctx
        .data(|d| d.get_temp::<f32>(width_mem_id))
        .unwrap_or_else(|| {
            let chars = msg.primary.chars().count()
                + msg.lens_badge.as_ref().map_or(0, |s| s.chars().count() + 3)
                + msg.scale_hint.as_ref().map_or(0, |s| s.chars().count() + 3);
            (chars as f32 * 6.4 + 24.0).clamp(110.0, 340.0)
        });

    let anchor_x = safe_rect.left() + 10.0;
    let default_y = viewport_rect.top() + 54.0;
    let anchor_y = match mode_pill_rect {
        Some(mp) if anchor_x + estimated_w + 8.0 > mp.left() => mp.bottom() + 6.0,
        _ => default_y,
    };
    let max_width = (safe_rect.right() - anchor_x - 10.0).clamp(120.0, 380.0);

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
    Some(rect)
}
