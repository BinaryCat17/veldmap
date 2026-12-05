//! Unified layer cards (`Raster`, `Vector`, `Custom Tile Overlay`) inside the
//! Left Floating `Layers` panel.
//!
//! Every header row is laid out with `egui::Sides::new().shrink_left()` so
//! long layer titles always truncate cleanly with zero button collisions.

use eframe::egui;
use veldmap_core::domain::{OPTICAL_BAND_ROLES, band_role_display_name, find_product_recipe};
use veldmap_core::tile::BandKey;

use crate::basemap::{XyzOverlayEdit, XyzOverlaySummary};
use crate::format;
use crate::layers::{
    CatalogMosaicCompareMode, CatalogMosaicEdit, DemMosaicEdit, DemMosaicSummary, LayerBandOption,
    LayerId, LayerSummary, LayerSummaryKind, LocalBandRoleOverride, LocalLensSpec,
    LocalLensSummary, OverlayEdit, ReliefEdit, SingleRasterEdit, SingleRasterSummary,
};
use crate::terrain::ReliefMode;
use crate::ui::icons::IconKind;
use crate::ui::theme;
use crate::ui::tools::DataToolKind;
use crate::ui::widgets::{
    compact_button, elevated_card_frame, icon_button_sized, paint_color_swatch,
    paint_loading_shimmer, segmented_control_with_tooltips, show_opacity_slider, small_mono,
};
use crate::ui::{
    BADGE_CLOUD_COLOR, BADGE_RECIPE_COLOR, ERROR_TEXT_COLOR, WARN_TEXT_COLOR, WorkspaceCommand,
};
use crate::vectors::{VectorEdit, VectorFormatKind, VectorLayerSummary};

use super::band_math_card::{
    show_band_math_controls, show_band_math_controls_with_options, show_qa_mask_controls,
};
use super::catalog_mosaic::{
    CatalogCompareSalts, catalog_mosaic_calm_status, mosaic_lenses_for_profile,
    show_catalog_mosaic_compare_style_controls,
};
use super::style_controls::{
    show_categorical_controls, show_nodata_override_controls, show_relief_controls_body,
    show_scientific_controls, show_single_raster_band_selector,
};
use super::timeline_card::show_timeline_controls;
use super::vector_style::show_style_and_label_controls;
use super::{EditPersist, LayerUiAction};

const CARD_ICON_BTN_PT: f32 = 20.0;

pub(super) fn dem_mosaic_calm_status(
    dm: &DemMosaicSummary,
    tiles_in_flight: bool,
) -> (String, String, bool) {
    let target_land = dm
        .visible_geocells
        .saturating_sub(dm.visible_ocean_geocells);
    let loaded = dm.visible_open_geocells.min(target_land);
    let mut parts = vec![format!(
        "{} visible ({loaded}/{target_land} land) · {}/{} open",
        dm.visible_geocells, dm.open_geocells, dm.max_open_geocells
    )];
    if dm.regional_overview {
        parts.push("regional overview".to_owned());
    }
    if dm.loading_geocells > 0 {
        parts.push(format!("{} loading", dm.loading_geocells));
    }
    if dm.ocean_geocells_cached > 0 {
        parts.push(format!("{} ocean", dm.ocean_geocells_cached));
    }
    let telemetry = parts.join(" · ");
    if dm.too_coarse {
        ("Zoom in to stream 30 m".to_owned(), telemetry, true)
    } else if dm.loading_geocells > 0 || tiles_in_flight {
        let label = if target_land > 0 {
            format!("Loading {loaded}/{target_land} tiles…")
        } else {
            "Loading 30 m terrain…".to_owned()
        };
        (label, telemetry, false)
    } else if target_land > 0 && dm.visible_open_geocells == 0 {
        if dm.failed_geocells > 0 {
            ("Terrain load failed".to_owned(), telemetry, true)
        } else if dm.is_offline {
            ("Offline · no cached terrain".to_owned(), telemetry, true)
        } else if dm.auto_stream_paused {
            ("Paused · no cached terrain".to_owned(), telemetry, true)
        } else {
            ("Waiting for 30 m terrain…".to_owned(), telemetry, false)
        }
    } else if dm.regional_overview {
        ("Ready · Regional overview".to_owned(), telemetry, false)
    } else {
        ("Ready · 30 m terrain".to_owned(), telemetry, false)
    }
}

/// Return `true` only when a raster layer is genuinely loading, hydrating,
/// discovering, or fetching tiles (never when Ready, hidden, or zoomed out
/// past `too_coarse`).
pub(super) fn raster_card_is_loading(layer: &LayerSummary) -> bool {
    if layer.is_reloading() {
        return true;
    }
    if !layer.visible {
        return false;
    }
    match &layer.kind {
        LayerSummaryKind::CatalogMosaic(cm) => {
            !cm.too_coarse && (cm.is_primary_loading() || layer.in_flight > 0 || layer.pass_active)
        }
        LayerSummaryKind::DemMosaic(dm) => {
            !dm.too_coarse && (dm.loading_geocells > 0 || layer.in_flight > 0 || layer.pass_active)
        }
        LayerSummaryKind::SingleRaster(_)
        | LayerSummaryKind::BandMath(_)
        | LayerSummaryKind::Timeline(_) => layer.pass_active || layer.in_flight > 0,
    }
}

fn distinct_data_band_choices(band_options: &[LayerBandOption]) -> Vec<(BandKey, String)> {
    let mut out: Vec<(BandKey, String)> = Vec::new();
    for opt in band_options {
        if matches!(opt.spec.band, BandKey::Display) {
            continue;
        }
        if !out.iter().any(|(k, _)| *k == opt.spec.band) {
            out.push((opt.spec.band, opt.label.clone()));
        }
    }
    out
}

fn show_local_band_role_overrides(
    ui: &mut egui::Ui,
    layer_id: LayerId,
    single: &SingleRasterSummary,
    actions: &mut Vec<LayerUiAction>,
) {
    let band_choices = distinct_data_band_choices(&single.band_options);
    if band_choices.len() < 2 {
        return;
    }
    let ll: &LocalLensSummary = &single.local_lens;
    egui::CollapsingHeader::new(egui::RichText::new("Band Roles").small())
        .id_salt(("local_band_roles", layer_id))
        .default_open(false)
        .show(ui, |ui| {
            for &role_key in OPTICAL_BAND_ROLES {
                let role_label = band_role_display_name(role_key);
                let current_band = ll
                    .resolved_roles
                    .iter()
                    .find(|(r, _)| r == role_key)
                    .map(|(_, k)| *k);
                let selected_text = current_band
                    .and_then(|k| {
                        band_choices
                            .iter()
                            .find(|(bk, _)| *bk == k)
                            .map(|(_, lbl)| lbl.as_str())
                    })
                    .unwrap_or("Unassigned");
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new(role_label).small());
                    egui::ComboBox::from_id_salt(("local_role_override", layer_id, role_key))
                        .selected_text(egui::RichText::new(selected_text).small())
                        .width(126.0)
                        .show_ui(ui, |ui| {
                            for (bk, lbl) in &band_choices {
                                let sel = current_band == Some(*bk);
                                if ui.selectable_label(sel, lbl).clicked() && !sel {
                                    actions.push(LayerUiAction::SetLocalBandRoleOverride {
                                        id: layer_id,
                                        override_entry: LocalBandRoleOverride {
                                            role: role_key.to_owned(),
                                            band: *bk,
                                            band_name: None,
                                        },
                                    });
                                }
                            }
                        });
                });
            }
        });
}

fn show_local_lens_selector(
    ui: &mut egui::Ui,
    layer_id: LayerId,
    single: &SingleRasterSummary,
    actions: &mut Vec<LayerUiAction>,
) {
    let ll = &single.local_lens;
    let is_multispectral = ll.active_recipe_id.is_some()
        || !ll.available_recipe_ids.is_empty()
        || distinct_data_band_choices(&single.band_options).len() >= 3;
    if !is_multispectral {
        return;
    }

    let current_label = ll
        .active_recipe_label
        .as_deref()
        .unwrap_or("Raw / Native Bands");
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new("Index")
                .small()
                .color(theme::TEXT_MUTED),
        );
        let combo_w = (ui.available_width() - 4.0).clamp(110.0, 196.0);
        egui::ComboBox::from_id_salt(("single_inline_lens", layer_id))
            .selected_text(egui::RichText::new(current_label).small())
            .width(combo_w)
            .show_ui(ui, |ui| {
                let raw_active = ll.active_recipe_id.is_none();
                if ui
                    .selectable_label(raw_active, "Raw / Native Bands")
                    .clicked()
                    && !raw_active
                {
                    actions.push(LayerUiAction::SetLocalLens {
                        id: layer_id,
                        spec: None,
                    });
                }
                for recipe_id in &ll.available_recipe_ids {
                    let label = find_product_recipe(recipe_id)
                        .map(|r| r.label)
                        .unwrap_or_else(|| recipe_id.clone());
                    let active = ll
                        .active_recipe_id
                        .as_deref()
                        .is_some_and(|cur| cur.eq_ignore_ascii_case(recipe_id));
                    if ui.selectable_label(active, label).clicked() && !active {
                        let mut spec = LocalLensSpec::for_recipe(recipe_id);
                        spec.role_overrides = ll.role_overrides.clone();
                        actions.push(LayerUiAction::SetLocalLens {
                            id: layer_id,
                            spec: Some(Box::new(spec)),
                        });
                    }
                }
                ui.separator();
                if ui
                    .button("Custom Band Math…")
                    .on_hover_text(
                        "Open Band Math & Canopy Height (CHM) Builder for custom expressions",
                    )
                    .clicked()
                {
                    actions.push(LayerUiAction::OpenDataTool(DataToolKind::BandMathBuilder));
                    ui.close();
                }
            });
    });
}

fn show_raster_overflow_menu(
    ui: &mut egui::Ui,
    layer: &LayerSummary,
    actions: &mut Vec<LayerUiAction>,
) {
    let id = layer.id;
    let menu_btn = egui::RichText::new("⋯")
        .small()
        .strong()
        .color(theme::TEXT_MUTED);
    ui.menu_button(menu_btn, |ui| {
        ui.set_min_width(188.0);
        let has_crs_override = matches!(
            &layer.kind,
            LayerSummaryKind::SingleRaster(s) if s.has_crs_override
        );
        let crs_tag = if has_crs_override {
            format!("CRS: {} (override)", layer.crs_label)
        } else {
            format!("CRS: {}", layer.crs_label)
        };
        ui.label(
            egui::RichText::new(crs_tag)
                .small()
                .color(theme::TEXT_MUTED),
        );
        if !layer.sample_info.is_empty() {
            ui.label(
                egui::RichText::new(format!("Data: {}", layer.sample_info))
                    .small()
                    .color(theme::TEXT_MUTED),
            );
        }
        ui.separator();

        if let Some(bounds) = layer.footprint
            && ui.button("Zoom to Extent").clicked()
        {
            actions.push(LayerUiAction::ZoomToExtent(bounds));
            ui.close();
        }
        if ui
            .button("Export Float32 GeoTIFF…")
            .on_hover_text("Export scientific Float32 GeoTIFF preserving CRS and masks")
            .clicked()
        {
            actions.push(LayerUiAction::Workspace(
                WorkspaceCommand::OpenExportGeoTiff(Some(id)),
            ));
            ui.close();
        }
        if let LayerSummaryKind::SingleRaster(single) = &layer.kind
            && !layer.is_remote
        {
            if single.can_override_crs
                && ui
                    .button("CRS Override…")
                    .on_hover_text("Override CRS or custom Transverse Mercator parameters")
                    .clicked()
            {
                actions.push(LayerUiAction::OpenCrsPicker(id, layer.name.clone()));
                ui.close();
            }
            if ui
                .add_enabled(!single.reloading, egui::Button::new("Reload"))
                .on_hover_text("Reload from disk (bypass local tile cache)")
                .clicked()
            {
                actions.push(LayerUiAction::ReloadBypassCache(id));
                ui.close();
            }
        }
        ui.separator();
        if ui.button("Remove").clicked() {
            actions.push(LayerUiAction::edit_raster(id, OverlayEdit::Remove));
            ui.close();
        }
    })
    .response
    .on_hover_text("Layer actions & info");
}

fn show_raster_header_row(
    ui: &mut egui::Ui,
    layer: &LayerSummary,
    has_non_drape_above: bool,
    actions: &mut Vec<LayerUiAction>,
) {
    let id = layer.id;
    let is_terrain_drape = layer.is_terrain_drape();
    let mut hover_tip = layer
        .remote_url
        .clone()
        .or_else(|| match &layer.kind {
            LayerSummaryKind::SingleRaster(s) if !s.path.as_os_str().is_empty() => {
                Some(s.path.display().to_string())
            }
            LayerSummaryKind::DemMosaic(dm) => Some(format!(
                "{} (Global 30 m, {})",
                dm.preset.default_title(),
                dm.preset.vertical_label()
            )),
            _ => None,
        })
        .unwrap_or_else(|| format!("{} — {}", layer.name, layer.sample_info));
    if let Some((w, h)) = layer.dimensions() {
        hover_tip.push_str(&format!("\nDimensions: {w} × {h} px"));
    }
    if let LayerSummaryKind::SingleRaster(s) = &layer.kind {
        if let Some(vlabel) = &s.vertical_geokey_label {
            hover_tip.push_str(&format!("\nVertical datum: {vlabel}"));
        }
        if let Some(sci) = &s.scientific {
            if let Some(units) = &sci.units {
                hover_tip.push_str(&format!("\nUnits: {units}"));
            }
            if sci.has_affine_scaling() {
                hover_tip.push_str(&format!("\nScale: {} · Offset: {}", sci.scale, sci.offset));
            }
        }
        if let Some(rel) = &s.relief
            && rel.has_affine_scaling()
        {
            hover_tip.push_str(&format!(
                "\nElevation scale: {} · offset: {}",
                rel.scale, rel.offset
            ));
        }
    }

    let (toggle_visible, ()) = egui::Sides::new().shrink_left().show(
        ui,
        |ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            let eye_icon = if layer.visible {
                IconKind::Eye
            } else {
                IconKind::EyeOff
            };
            let eye_tip = if layer.visible {
                "Hide layer"
            } else {
                "Show layer"
            };
            let clicked =
                icon_button_sized(ui, eye_icon, CARD_ICON_BTN_PT, false, true, eye_tip).clicked();
            let title_color = if layer.visible {
                theme::TEXT_PRIMARY
            } else {
                theme::TEXT_MUTED
            };
            ui.add(
                egui::Label::new(
                    egui::RichText::new(&layer.name)
                        .small()
                        .strong()
                        .color(title_color),
                )
                .truncate(),
            )
            .on_hover_text(hover_tip);
            clicked
        },
        |ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            show_raster_overflow_menu(ui, layer, actions);
            if is_terrain_drape {
                egui::Frame::NONE
                    .fill(theme::INPUT_WELL_BG)
                    .stroke(egui::Stroke::new(1.0, theme::HAIRLINE_BORDER))
                    .corner_radius(4.0)
                    .inner_margin(egui::Margin::symmetric(5, 1))
                    .show(ui, |ui| {
                        ui.label(
                            egui::RichText::new("Draped on top")
                                .font(egui::FontId::proportional(10.0))
                                .color(theme::TEXT_MUTED),
                        );
                    })
                    .response
                    .on_hover_text("Terrain relief drapes above imagery layers");
            } else {
                if icon_button_sized(
                    ui,
                    IconKind::ChevronDown,
                    CARD_ICON_BTN_PT,
                    false,
                    layer.can_move_down,
                    "Move layer down",
                )
                .clicked()
                    && layer.can_move_down
                {
                    actions.push(LayerUiAction::edit_raster(id, OverlayEdit::MoveDown));
                }
                let effective_can_move_up = layer.can_move_up && has_non_drape_above;
                if icon_button_sized(
                    ui,
                    IconKind::ChevronUp,
                    CARD_ICON_BTN_PT,
                    false,
                    effective_can_move_up,
                    "Move layer up",
                )
                .clicked()
                    && effective_can_move_up
                {
                    actions.push(LayerUiAction::edit_raster(id, OverlayEdit::MoveUp));
                }
            }
        },
    );
    if toggle_visible {
        actions.push(LayerUiAction::edit_raster(
            id,
            OverlayEdit::SetVisible(!layer.visible),
        ));
    }
}

fn show_raster_status_and_inline_controls(
    ui: &mut egui::Ui,
    layer: &LayerSummary,
    suppress_zoom_in_cta: bool,
    actions: &mut Vec<LayerUiAction>,
) {
    let id = layer.id;
    let reloading = layer.is_reloading();
    let tiles_in_flight = layer.visible && (layer.pass_active || layer.in_flight > 0);
    let is_loading = raster_card_is_loading(layer);

    match &layer.kind {
        LayerSummaryKind::CatalogMosaic(cm) => {
            let (calm_text, telemetry_tip, is_warn) =
                catalog_mosaic_calm_status(cm, tiles_in_flight);
            let color = if is_warn {
                WARN_TEXT_COLOR
            } else {
                theme::TEXT_MUTED
            };
            if cm.too_coarse && !suppress_zoom_in_cta {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    ui.add(
                        egui::Label::new(egui::RichText::new(calm_text).small().color(color))
                            .truncate(),
                    )
                    .on_hover_text(&telemetry_tip);
                    if compact_button(ui, "Zoom in")
                        .on_hover_text("Fly smoothly to 10 m Sentinel-2 streaming altitude")
                        .clicked()
                    {
                        actions.push(LayerUiAction::ZoomInToLayer(id));
                    }
                });
            } else {
                ui.label(egui::RichText::new(calm_text).small().color(color))
                    .on_hover_text(telemetry_tip);
            }

            if cm.last_error.is_some() || cm.failed_scenes > 0 {
                ui.horizontal(|ui| {
                    let lbl = if cm.failed_scenes == 1 {
                        "1 scene failed".to_owned()
                    } else if cm.failed_scenes > 1 {
                        format!("{} scenes failed", cm.failed_scenes)
                    } else {
                        "Catalog error".to_owned()
                    };
                    let err_resp =
                        ui.colored_label(ERROR_TEXT_COLOR, egui::RichText::new(lbl).small());
                    if let Some(ref err) = cm.last_error {
                        err_resp.on_hover_text(err);
                    }
                    if compact_button(ui, "Retry").clicked() {
                        actions.push(LayerUiAction::edit_raster(
                            id,
                            OverlayEdit::CatalogMosaic(CatalogMosaicEdit::RetryFailed),
                        ));
                    }
                });
            }

            // Inline Index ComboBox owned by CatalogMosaic (NEVER includes "Custom Band Math…").
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("Index")
                        .small()
                        .color(theme::TEXT_MUTED),
                );
                let combo_w = (ui.available_width() - 4.0).clamp(110.0, 196.0);
                let current_label = cm.lens.label();
                egui::ComboBox::from_id_salt(("cm_inline_index", id))
                    .selected_text(egui::RichText::new(&current_label).small())
                    .width(combo_w)
                    .show_ui(ui, |ui| {
                        for lens in mosaic_lenses_for_profile(cm.sensor_profile_id.as_deref()) {
                            let active = cm.lens == lens;
                            let lbl = lens.menu_label();
                            if ui.selectable_label(active, lbl).clicked() && !active {
                                actions.push(LayerUiAction::edit_raster(
                                    id,
                                    OverlayEdit::CatalogMosaic(CatalogMosaicEdit::SetLens(lens)),
                                ));
                            }
                        }
                    });
            });
        }
        LayerSummaryKind::DemMosaic(dm) => {
            let (calm_text, telemetry_tip, is_warn) = dem_mosaic_calm_status(dm, tiles_in_flight);
            let color = if is_warn {
                WARN_TEXT_COLOR
            } else {
                theme::TEXT_MUTED
            };
            if dm.too_coarse && !suppress_zoom_in_cta {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    ui.add(
                        egui::Label::new(egui::RichText::new(calm_text).small().color(color))
                            .truncate(),
                    )
                    .on_hover_text(&telemetry_tip);
                    if compact_button(ui, "Zoom in")
                        .on_hover_text("Fly smoothly to 30 m COP-DEM streaming altitude")
                        .clicked()
                    {
                        actions.push(LayerUiAction::ZoomInToLayer(id));
                    }
                });
            } else {
                ui.label(egui::RichText::new(calm_text).small().color(color))
                    .on_hover_text(telemetry_tip);
            }

            if dm.failed_geocells > 0 {
                ui.horizontal(|ui| {
                    let failed_lbl = if dm.failed_geocells == 1 {
                        "1 tile failed".to_owned()
                    } else {
                        format!("{} tiles failed", dm.failed_geocells)
                    };
                    let err_resp =
                        ui.colored_label(ERROR_TEXT_COLOR, egui::RichText::new(failed_lbl).small());
                    if let Some(ref err) = dm.last_error {
                        err_resp.on_hover_text(err);
                    }
                    if compact_button(ui, "Retry").clicked() {
                        actions.push(LayerUiAction::edit_raster(
                            id,
                            OverlayEdit::DemMosaic(DemMosaicEdit::RetryFailed),
                        ));
                    }
                });
            }

            let relief_options = ReliefMode::ALL.map(|m| (m, m.short_label(), Some(m.label())));
            if let Some(next_mode) =
                segmented_control_with_tooltips(ui, dm.relief.mode, &relief_options)
            {
                actions.push(LayerUiAction::edit_raster(
                    id,
                    OverlayEdit::DemMosaic(DemMosaicEdit::Relief(ReliefEdit::Mode(next_mode))),
                ));
            }
        }
        LayerSummaryKind::SingleRaster(single) => {
            ui.horizontal_wrapped(|ui| {
                if layer.is_remote {
                    ui.colored_label(
                        BADGE_CLOUD_COLOR,
                        egui::RichText::new("Cloud COG").small().strong(),
                    );
                }
                if let Some((mx, my)) = layer.source_pixel_size_m {
                    ui.label(
                        egui::RichText::new(format::format_source_pixel_size(mx, my))
                            .small()
                            .color(theme::TEXT_MUTED),
                    );
                }
                if reloading {
                    ui.label(
                        egui::RichText::new("Reloading…")
                            .small()
                            .color(theme::TEXT_MUTED),
                    );
                } else if is_loading {
                    ui.label(
                        egui::RichText::new("Loading…")
                            .small()
                            .color(theme::TEXT_MUTED),
                    );
                }
            });
            show_local_lens_selector(ui, id, single, actions);
            if let Some(ref relief) = single.relief
                && single.local_lens.style.is_none()
                && let Some(next_mode) = segmented_control_with_tooltips(
                    ui,
                    relief.mode,
                    &ReliefMode::ALL.map(|m| (m, m.short_label(), Some(m.label()))),
                )
            {
                actions.push(LayerUiAction::edit_raster(
                    id,
                    OverlayEdit::SingleRaster(SingleRasterEdit::Relief(ReliefEdit::Mode(
                        next_mode,
                    ))),
                ));
            }
        }
        LayerSummaryKind::BandMath(bm) => {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(
                    BADGE_RECIPE_COLOR,
                    egui::RichText::new(&bm.recipe_label).small().strong(),
                );
                if let Some((mx, my)) = layer.source_pixel_size_m {
                    ui.label(
                        egui::RichText::new(format::format_source_pixel_size(mx, my))
                            .small()
                            .color(theme::TEXT_MUTED),
                    );
                }
            });
        }
        LayerSummaryKind::Timeline(tl) => {
            ui.horizontal_wrapped(|ui| {
                let tl_lbl = if tl.epochs.len() == 1 {
                    "Timeline (1 date)".to_owned()
                } else {
                    format!("Timeline ({} dates)", tl.epochs.len())
                };
                ui.colored_label(
                    BADGE_RECIPE_COLOR,
                    egui::RichText::new(tl_lbl).small().strong(),
                );
                if let Some(ep) = tl.epochs.get(tl.active_idx) {
                    ui.label(small_mono(&ep.date_label).color(theme::TEXT_MUTED));
                }
            });
        }
    }

    if is_loading {
        paint_loading_shimmer(ui);
    }

    if layer.detail_limit_level > 0 {
        ui.colored_label(
            WARN_TEXT_COLOR,
            egui::RichText::new(format!(
                "Detail capped at level {} (memory budget)",
                layer.detail_limit_level
            ))
            .small(),
        );
    }
    if let Some(warn) = &layer.datum_warning {
        ui.colored_label(WARN_TEXT_COLOR, egui::RichText::new(warn).small());
    }
    if let Some(err) = &layer.last_error {
        ui.colored_label(ERROR_TEXT_COLOR, egui::RichText::new(err).small());
    }
}

fn show_raster_style_section(
    ui: &mut egui::Ui,
    layer: &LayerSummary,
    actions: &mut Vec<LayerUiAction>,
) {
    let id = layer.id;
    if let Some((opacity, commit)) = show_opacity_slider(ui, ("layer_op", id), layer.opacity) {
        actions.push(LayerUiAction::edit_raster_drag(
            id,
            OverlayEdit::SetOpacity(opacity),
            commit,
        ));
    }

    match &layer.kind {
        LayerSummaryKind::SingleRaster(single) => {
            show_single_raster_band_selector(ui, id, "style_band_sel", 148.0, single, actions);
            if let Some(ref lens_bm) = single.local_lens.style {
                show_band_math_controls_with_options(
                    ui,
                    id,
                    lens_bm,
                    true,
                    true,
                    actions,
                    |bm_edit| OverlayEdit::SingleRaster(SingleRasterEdit::LocalLensStyle(bm_edit)),
                );
            } else if let Some(ref sci) = single.scientific {
                show_scientific_controls(ui, id, sci, actions);
            } else if let Some(ref relief) = single.relief {
                // Inline Hillshade | Slope | Aspect | Elev pills already shown on card -> zero duplicate Relief dropdown!
                show_relief_controls_body(ui, id, relief, actions, |e| {
                    OverlayEdit::SingleRaster(SingleRasterEdit::Relief(e))
                });
            } else if let Some(cat) = single.categorical {
                show_categorical_controls(ui, id, cat, actions);
            }
            show_nodata_override_controls(
                ui,
                id,
                single.nodata_override,
                single.source_nodata,
                single.scientific.is_none()
                    && single.relief.is_none()
                    && single.categorical.is_none(),
                actions,
                OverlayEdit::SingleRaster,
            );
            show_local_band_role_overrides(ui, id, single, actions);
        }
        LayerSummaryKind::CatalogMosaic(cm) => {
            let is_scalar_diff = cm.has_clock_comparison
                && matches!(cm.compare, CatalogMosaicCompareMode::ScalarDiff);
            show_catalog_mosaic_compare_style_controls(
                ui,
                id,
                cm,
                CatalogCompareSalts {
                    blend: "layer_cm_blend_t",
                    cmap: "layer_cm_diff_cmap",
                    stretch: "layer_cm_diff_stretch",
                },
                actions,
            );
            if cm.lens.is_analytical() || cm.band_math.qa_mask_enabled {
                show_band_math_controls_with_options(
                    ui,
                    id,
                    &cm.band_math,
                    !is_scalar_diff,
                    true,
                    actions,
                    |e| OverlayEdit::CatalogMosaic(CatalogMosaicEdit::BandMath(e)),
                );
            } else if cm.band_math.has_qa {
                let mut wrap = |e| OverlayEdit::CatalogMosaic(CatalogMosaicEdit::BandMath(e));
                show_qa_mask_controls(ui, id, &cm.band_math, actions, &mut wrap);
            }
        }
        LayerSummaryKind::BandMath(bm) => {
            show_band_math_controls(ui, id, bm, actions);
        }
        LayerSummaryKind::Timeline(tl) => {
            show_timeline_controls(ui, id, tl, actions);
        }
        LayerSummaryKind::DemMosaic(dm) => {
            // Inline Hillshade | Slope | Aspect pills already shown on card -> zero duplicate Relief dropdown!
            show_relief_controls_body(ui, id, &dm.relief, actions, |e| {
                OverlayEdit::DemMosaic(DemMosaicEdit::Relief(e))
            });
        }
    }
}

/// Render a unified Raster layer card (`SingleRaster`, `CatalogMosaic`,
/// `BandMath`, `Timeline`, or `DemMosaic`).
pub(super) fn show_raster_card(
    ui: &mut egui::Ui,
    layer: &LayerSummary,
    has_non_drape_above: bool,
    suppress_zoom_in_cta: bool,
    actions: &mut Vec<LayerUiAction>,
) {
    ui.push_id(("unified_raster_card", layer.id), |ui| {
        elevated_card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            show_raster_header_row(ui, layer, has_non_drape_above, actions);
            show_raster_status_and_inline_controls(ui, layer, suppress_zoom_in_cta, actions);

            egui::CollapsingHeader::new(egui::RichText::new("Style").small())
                .id_salt(("layer_style", layer.id))
                .default_open(false)
                .show(ui, |ui| {
                    show_raster_style_section(ui, layer, actions);
                });
        });
    });
    ui.add_space(4.0);
}

/// Render a unified Vector layer card with `Table`, `Analyze`, `Edit`,
/// `Save / Export…`, and clickable amber `● Unsaved` badge.
pub(super) fn show_vector_card(
    ui: &mut egui::Ui,
    vec_layer: &VectorLayerSummary,
    actions: &mut Vec<LayerUiAction>,
) {
    let id = vec_layer.id;
    ui.push_id(("unified_vec_card", id), |ui| {
        elevated_card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            let mut tip = if vec_layer.format == VectorFormatKind::DrawnAoi {
                format!(
                    "{} — Drawn AOI (saved inline with workspace; export as .gpkg or .geojson for external GIS)",
                    vec_layer.name
                )
            } else {
                vec_layer.path.display().to_string()
            };
            if vec_layer.triangle_count > 0
                || vec_layer.line_segment_count > 0
                || vec_layer.point_count > 0
            {
                tip.push_str(&format!(
                    "\nGeometry: {} tris · {} line segs · {} pts",
                    vec_layer.triangle_count, vec_layer.line_segment_count, vec_layer.point_count
                ));
            }

            let (toggle_visible, ()) = egui::Sides::new().shrink_left().show(
                ui,
                |ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    let eye_icon = if vec_layer.visible {
                        IconKind::Eye
                    } else {
                        IconKind::EyeOff
                    };
                    let clicked = icon_button_sized(
                        ui,
                        eye_icon,
                        CARD_ICON_BTN_PT,
                        false,
                        true,
                        if vec_layer.visible {
                            "Hide layer"
                        } else {
                            "Show layer"
                        },
                    )
                    .clicked();
                    let swatch = egui::Color32::from_rgb(
                        vec_layer.color_rgb[0],
                        vec_layer.color_rgb[1],
                        vec_layer.color_rgb[2],
                    );
                    paint_color_swatch(ui, 8.0, 2.0, swatch);
                    let title_color = if vec_layer.visible {
                        theme::TEXT_PRIMARY
                    } else {
                        theme::TEXT_MUTED
                    };
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(&vec_layer.name)
                                .small()
                                .strong()
                                .color(title_color),
                        )
                        .truncate(),
                    )
                    .on_hover_text(&tip);
                    clicked
                },
                |ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    let menu_btn = egui::RichText::new("⋯")
                        .small()
                        .strong()
                        .color(theme::TEXT_MUTED);
                    ui.menu_button(menu_btn, |ui| {
                        ui.set_min_width(180.0);
                        let crs = vec_layer
                            .source_crs_label
                            .as_deref()
                            .unwrap_or("EPSG:4326 (WGS84)");
                        ui.label(
                            egui::RichText::new(format!("CRS: {crs}"))
                                .small()
                                .color(theme::TEXT_MUTED),
                        );
                        if let Some(warn) = vec_layer.datum_warning.as_deref() {
                            ui.colored_label(WARN_TEXT_COLOR, egui::RichText::new(warn).small());
                        }
                        ui.separator();
                        if let Some(bounds) = vec_layer.footprint
                            && ui.button("Zoom to Extent").clicked()
                        {
                            actions.push(LayerUiAction::ZoomToExtent(bounds));
                            ui.close();
                        }
                        if vec_layer.has_polygons
                            && ui
                                .button("Use as STAC AOI")
                                .on_hover_text(
                                    "Use this polygon layer as the STAC Catalog search AOI",
                                )
                                .clicked()
                        {
                            actions.push(LayerUiAction::Workspace(
                                WorkspaceCommand::UseVectorAsStacAoi(id),
                            ));
                            ui.close();
                        }
                        ui.separator();
                        if ui.button("Remove").clicked() {
                            actions.push(LayerUiAction::edit_vector(id, VectorEdit::Remove));
                            ui.close();
                        }
                    })
                    .response
                    .on_hover_text("Vector layer actions & info");
                },
            );
            if toggle_visible {
                actions.push(LayerUiAction::edit_vector(
                    id,
                    VectorEdit::SetVisible(!vec_layer.visible),
                ));
            }

            // Calm metadata + clickable amber `● Unsaved` badge.
            ui.horizontal_wrapped(|ui| {
                let feat_label = if vec_layer.feature_count == 1 {
                    "1 feature".to_owned()
                } else {
                    format!("{} features", vec_layer.feature_count)
                };
                ui.label(
                    egui::RichText::new(format!("{} · {feat_label}", vec_layer.format.label()))
                        .small()
                        .color(theme::TEXT_MUTED),
                );
                let show_unsaved = match vec_layer.format {
                    VectorFormatKind::DrawnAoi => vec_layer.feature_count > 0,
                    _ => vec_layer.is_dirty,
                };
                if show_unsaved {
                    let badge = ui
                        .add(
                            egui::Button::new(
                                egui::RichText::new("● Unsaved")
                                    .small()
                                    .strong()
                                    .color(WARN_TEXT_COLOR),
                            )
                            .fill(egui::Color32::TRANSPARENT)
                            .stroke(egui::Stroke::new(1.0, WARN_TEXT_COLOR.gamma_multiply(0.5)))
                            .corner_radius(4.0),
                        )
                        .on_hover_text("Click to Save As GeoPackage (.gpkg)");
                    if badge.clicked() {
                        actions.push(LayerUiAction::SaveVectorLayer {
                            id,
                            format: VectorFormatKind::GeoPackage,
                        });
                    }
                }
            });

            if vec_layer.truncated.any() {
                ui.colored_label(
                    WARN_TEXT_COLOR,
                    egui::RichText::new("Large dataset truncated at GPU mesh cap").small(),
                );
            }

            // 1-click vector actions: Table | Analyze | Edit | Save / Export…
            ui.add_space(2.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                if compact_button(ui, "Table")
                    .on_hover_text("Open attribute table in Inspector")
                    .clicked()
                {
                    actions.push(LayerUiAction::OpenVectorTable(id));
                }
                if vec_layer.has_polygons
                    && compact_button(ui, "Analyze")
                        .on_hover_text("Run AOI zonal analysis in Inspector")
                        .clicked()
                {
                    actions.push(LayerUiAction::Workspace(
                        WorkspaceCommand::AnalyzeVectorAoi(id),
                    ));
                }
                if compact_button(ui, "Edit")
                    .on_hover_text("Edit boundaries, vertices, and feature properties")
                    .clicked()
                {
                    actions.push(LayerUiAction::EditVectorLayer(id));
                }
                ui.menu_button(egui::RichText::new("Save ▾").small(), |ui| {
                    if ui
                        .button("Save / Export GeoPackage (.gpkg)…")
                        .on_hover_text("Export boundaries and typed attributes as GeoPackage")
                        .clicked()
                    {
                        actions.push(LayerUiAction::SaveVectorLayer {
                            id,
                            format: VectorFormatKind::GeoPackage,
                        });
                        ui.close();
                    }
                    if ui
                        .button("Save / Export GeoJSON (.geojson)…")
                        .on_hover_text("Export boundaries and attributes as RFC 7946 GeoJSON")
                        .clicked()
                    {
                        actions.push(LayerUiAction::SaveVectorLayer {
                            id,
                            format: VectorFormatKind::GeoJson,
                        });
                        ui.close();
                    }
                });
            });

            egui::CollapsingHeader::new(egui::RichText::new("Style").small())
                .id_salt(("vec_style", id))
                .default_open(false)
                .show(ui, |ui| {
                    if let Some((opacity, commit)) =
                        show_opacity_slider(ui, ("vec_op", id), vec_layer.opacity)
                    {
                        actions.push(LayerUiAction::edit_vector_drag(
                            id,
                            VectorEdit::SetOpacity(opacity),
                            commit,
                        ));
                    }
                    if vec_layer.has_polygons {
                        let mut outline_only = vec_layer.outline_only;
                        if ui.checkbox(&mut outline_only, "Outline only").changed() {
                            actions.push(LayerUiAction::edit_vector(
                                id,
                                VectorEdit::SetOutlineOnly(outline_only),
                            ));
                        }
                    }
                    show_style_and_label_controls(ui, vec_layer, actions);
                });
        });
    });
    ui.add_space(4.0);
}

/// Render a transparent Custom Tile Layer (XYZ / TMS) Map Overlay card.
pub(super) fn show_xyz_overlay_card(
    ui: &mut egui::Ui,
    ov: &XyzOverlaySummary,
    idx: usize,
    total: usize,
    actions: &mut Vec<LayerUiAction>,
) {
    ui.push_id(("unified_xyz_card", ov.id.0), |ui| {
        elevated_card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            let (toggle_visible, ()) = egui::Sides::new().shrink_left().show(
                ui,
                |ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    let eye_icon = if ov.visible {
                        IconKind::Eye
                    } else {
                        IconKind::EyeOff
                    };
                    let clicked = icon_button_sized(
                        ui,
                        eye_icon,
                        CARD_ICON_BTN_PT,
                        false,
                        true,
                        if ov.visible {
                            "Hide overlay"
                        } else {
                            "Show overlay"
                        },
                    )
                    .clicked();
                    let title_color = if ov.visible {
                        theme::TEXT_PRIMARY
                    } else {
                        theme::TEXT_MUTED
                    };
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(&ov.name)
                                .small()
                                .strong()
                                .color(title_color),
                        )
                        .truncate(),
                    )
                    .on_hover_text(&ov.name);
                    clicked
                },
                |ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    let menu_btn = egui::RichText::new("⋯")
                        .small()
                        .strong()
                        .color(theme::TEXT_MUTED);
                    ui.menu_button(menu_btn, |ui| {
                        ui.set_min_width(156.0);
                        ui.label(
                            egui::RichText::new(format!("Max zoom: z≤{}", ov.max_level))
                                .small()
                                .color(theme::TEXT_MUTED),
                        );
                        ui.separator();
                        if ui.button("Remove").clicked() {
                            actions.push(LayerUiAction::EditXyzOverlay {
                                id: ov.id,
                                edit: XyzOverlayEdit::Remove,
                                persist: EditPersist::OnChange,
                            });
                            ui.close();
                        }
                    })
                    .response
                    .on_hover_text("Overlay actions & info");
                    let can_down = idx > 0;
                    if icon_button_sized(
                        ui,
                        IconKind::ChevronDown,
                        CARD_ICON_BTN_PT,
                        false,
                        can_down,
                        "Move overlay down",
                    )
                    .clicked()
                        && can_down
                    {
                        actions.push(LayerUiAction::EditXyzOverlay {
                            id: ov.id,
                            edit: XyzOverlayEdit::MoveDown,
                            persist: EditPersist::OnChange,
                        });
                    }
                    let can_up = idx + 1 < total;
                    if icon_button_sized(
                        ui,
                        IconKind::ChevronUp,
                        CARD_ICON_BTN_PT,
                        false,
                        can_up,
                        "Move overlay up",
                    )
                    .clicked()
                        && can_up
                    {
                        actions.push(LayerUiAction::EditXyzOverlay {
                            id: ov.id,
                            edit: XyzOverlayEdit::MoveUp,
                            persist: EditPersist::OnChange,
                        });
                    }
                },
            );
            if toggle_visible {
                actions.push(LayerUiAction::EditXyzOverlay {
                    id: ov.id,
                    edit: XyzOverlayEdit::SetVisible(!ov.visible),
                    persist: EditPersist::OnChange,
                });
            }

            ui.horizontal_wrapped(|ui| {
                let meta = match ov.profile_name.as_deref() {
                    Some(p) => format!("Map Overlay · {p}"),
                    None => format!("Map Overlay · z≤{}", ov.max_level),
                };
                ui.label(egui::RichText::new(meta).small().color(theme::TEXT_MUTED));
                if let Some(err) = ov.config_error.as_deref() {
                    ui.colored_label(ERROR_TEXT_COLOR, egui::RichText::new("Invalid URL").small())
                        .on_hover_text(err);
                } else if ov.offline_mode {
                    ui.colored_label(WARN_TEXT_COLOR, egui::RichText::new("Offline").small());
                } else if ov.streaming_paused {
                    ui.colored_label(WARN_TEXT_COLOR, egui::RichText::new("Paused").small())
                        .on_hover_text("Background streaming paused (Metered); using cached tiles");
                } else if ov.status.offline || ov.status.failed_count > 0 {
                    let hover = ov
                        .status
                        .last_error
                        .as_deref()
                        .unwrap_or("Tile server unreachable");
                    ui.colored_label(WARN_TEXT_COLOR, egui::RichText::new("Tile error").small())
                        .on_hover_text(hover);
                    if ui.small_button("Retry").clicked() {
                        actions.push(LayerUiAction::EditXyzOverlay {
                            id: ov.id,
                            edit: XyzOverlayEdit::Retry,
                            persist: EditPersist::OnCommit(false),
                        });
                    }
                } else if ov.status.in_flight > 0 || ov.status.queued > 0 {
                    ui.label(
                        egui::RichText::new("Streaming…")
                            .small()
                            .color(theme::TEXT_MUTED),
                    )
                    .on_hover_text(format!(
                        "{} in flight · {} queued",
                        ov.status.in_flight, ov.status.queued
                    ));
                }
            });

            egui::CollapsingHeader::new(egui::RichText::new("Style").small())
                .id_salt(("xyz_style", ov.id.0))
                .default_open(false)
                .show(ui, |ui| {
                    if let Some((opacity, commit)) =
                        show_opacity_slider(ui, ("xyz_op", ov.id.0), ov.opacity)
                    {
                        actions.push(LayerUiAction::EditXyzOverlay {
                            id: ov.id,
                            edit: XyzOverlayEdit::SetOpacity(opacity),
                            persist: EditPersist::OnCommit(commit),
                        });
                    }
                });
        });
    });
    ui.add_space(4.0);
}
