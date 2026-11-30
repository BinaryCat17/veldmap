//! Raster overlay layer card rendering inside the Layer List panel.

use eframe::egui;

use crate::format;
use crate::layers::{DemMosaicEdit, LayerSummary, LayerSummaryKind, OverlayEdit};
use crate::ui::widgets::{paint_loading_shimmer, show_opacity_slider};
use crate::ui::{BADGE_CLOUD_COLOR, BADGE_RECIPE_COLOR, ERROR_TEXT_COLOR, WARN_TEXT_COLOR};

use super::LayerUiAction;
use super::band_math_card::{show_band_math_controls, show_band_math_controls_with_options};
use super::style_controls::{
    show_categorical_controls, show_nodata_override_controls, show_relief_controls,
    show_relief_controls_with, show_scientific_controls,
};
use super::timeline_card::show_timeline_controls;

fn show_layer_status_banners(ui: &mut egui::Ui, layer: &LayerSummary) {
    if layer.detail_limit_level > 0 {
        ui.colored_label(
            WARN_TEXT_COLOR,
            egui::RichText::new(format!(
                "Detail limited to level {} (memory budget)",
                layer.detail_limit_level
            ))
            .small(),
        );
    }

    if let Some(warn) = &layer.datum_warning {
        ui.colored_label(WARN_TEXT_COLOR, egui::RichText::new(warn).small());
    }

    if let Some(err) = &layer.last_error {
        ui.colored_label(
            ERROR_TEXT_COLOR,
            egui::RichText::new(format!("Partial/reload error: {err}")).small(),
        );
    }
}

fn show_layer_controls(ui: &mut egui::Ui, layer: &LayerSummary, actions: &mut Vec<LayerUiAction>) {
    if let Some((opacity, commit)) = show_opacity_slider(ui, ("raster", layer.id), layer.opacity) {
        actions.push(LayerUiAction::edit_raster_drag(
            layer.id,
            OverlayEdit::SetOpacity(opacity),
            commit,
        ));
    }

    match &layer.kind {
        LayerSummaryKind::SingleRaster(single) => {
            if single.band_options.len() > 1 {
                let is_selected = |opt: &crate::layers::LayerBandOption| {
                    opt.track == single.active_track && opt.spec.band == single.active_spec.band
                };
                let fallback_label;
                let current_label = match single.band_options.iter().find(|opt| is_selected(opt)) {
                    Some(opt) => opt.label.as_str(),
                    None => {
                        fallback_label = match (single.active_spec.band, single.active_track) {
                            (
                                veldmap_core::tile::BandKey::Index(i),
                                crate::layers::TrackKind::Relief,
                            ) => format!("Band {} · Terrain Relief (DEM)", i + 1),
                            _ => "Display (RGB)".to_owned(),
                        };
                        fallback_label.as_str()
                    }
                };
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Band").small());
                    egui::ComboBox::from_id_salt(("band_select", layer.id))
                        .selected_text(egui::RichText::new(current_label).small())
                        .width(172.0)
                        .show_ui(ui, |ui| {
                            for opt in &single.band_options {
                                let selected = is_selected(opt);
                                if ui.selectable_label(selected, &opt.label).clicked() && !selected
                                {
                                    actions.push(LayerUiAction::SetStream(layer.id, opt.spec));
                                }
                            }
                        });
                });
            }

            if let Some(ref sci) = single.scientific {
                show_scientific_controls(ui, layer.id, sci, actions);
            } else if let Some(ref relief) = single.relief {
                show_relief_controls(ui, layer.id, relief, actions);
            } else if let Some(cat) = single.categorical {
                show_categorical_controls(ui, layer.id, cat, actions);
            }

            show_nodata_override_controls(
                ui,
                layer.id,
                single.nodata_override,
                single.source_nodata,
                single.scientific.is_none()
                    && single.relief.is_none()
                    && single.categorical.is_none(),
                actions,
                OverlayEdit::SingleRaster,
            );
        }
        LayerSummaryKind::BandMath(bm) => {
            show_band_math_controls(ui, layer.id, bm, actions);
        }
        LayerSummaryKind::Timeline(tl) => {
            show_timeline_controls(ui, layer.id, tl, actions);
        }
        LayerSummaryKind::DemMosaic(dm) => {
            if dm.too_coarse {
                ui.colored_label(
                    WARN_TEXT_COLOR,
                    egui::RichText::new("Zoom in to load 30 m COP-DEM tiles").small(),
                );
            } else {
                let mut parts = vec![format!(
                    "{} visible · {}/{} open",
                    dm.visible_geocells, dm.open_geocells, dm.max_open_geocells
                )];
                if dm.loading_geocells > 0 {
                    parts.push(format!("{} loading", dm.loading_geocells));
                }
                if dm.ocean_geocells_cached > 0 {
                    parts.push(format!("{} ocean", dm.ocean_geocells_cached));
                }
                ui.weak(egui::RichText::new(parts.join(" · ")).small());
            }
            if dm.failed_geocells > 0 {
                ui.horizontal(|ui| {
                    let err_lbl = ui.colored_label(
                        ERROR_TEXT_COLOR,
                        egui::RichText::new(format!(
                            "{} geocell(s) failed to load",
                            dm.failed_geocells
                        ))
                        .small(),
                    );
                    if let Some(ref err) = dm.last_error {
                        err_lbl.on_hover_text(err);
                    }
                    if ui
                        .small_button("Retry")
                        .on_hover_text("Retry failed 1°×1° geocell requests")
                        .clicked()
                    {
                        actions.push(LayerUiAction::edit_raster(
                            layer.id,
                            OverlayEdit::DemMosaic(DemMosaicEdit::RetryFailed),
                        ));
                    }
                });
            }
            show_relief_controls_with(ui, layer.id, &dm.relief, actions, |e| {
                OverlayEdit::DemMosaic(DemMosaicEdit::Relief(e))
            });
        }
        LayerSummaryKind::CatalogMosaic(cm) => {
            use crate::layers::{
                BandMathPreset, CatalogMosaicCompareMode, CatalogMosaicEdit, CatalogMosaicLens,
            };
            if cm.too_coarse {
                ui.colored_label(
                    WARN_TEXT_COLOR,
                    egui::RichText::new(format!(
                        "Zoom in to ≤{:.0} m/px (≤{} MGRS tiles) to stream 10 m {}",
                        cm.required_mpp,
                        cm.max_tiles,
                        cm.lens.label()
                    ))
                    .small(),
                );
            } else {
                let mut parts = vec![format!(
                    "{} open · {} MGRS",
                    cm.visible_open_scenes, cm.visible_mgrs_count
                )];
                if cm.discovering_pages > 0 {
                    parts.push(format!("{} catalog", cm.discovering_pages));
                }
                if cm.hydrating_items > 0 {
                    parts.push(format!("{} hydrating", cm.hydrating_items));
                }
                if cm.loading_scenes > 0 {
                    parts.push(format!("{} loading", cm.loading_scenes));
                }
                ui.weak(egui::RichText::new(parts.join(" · ")).small());
            }
            if let Some(ref err) = cm.last_error {
                ui.horizontal(|ui| {
                    ui.colored_label(
                        ERROR_TEXT_COLOR,
                        egui::RichText::new("Catalog error").small(),
                    )
                    .on_hover_text(err);
                    if ui.small_button("Retry").clicked() {
                        actions.push(LayerUiAction::edit_raster(
                            layer.id,
                            OverlayEdit::CatalogMosaic(CatalogMosaicEdit::RetryFailed),
                        ));
                    }
                });
            }
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new("Lens").small());
                for lens in [
                    CatalogMosaicLens::TrueColor,
                    CatalogMosaicLens::Analytical(BandMathPreset::Ndvi),
                    CatalogMosaicLens::Analytical(BandMathPreset::Ndwi),
                    CatalogMosaicLens::Analytical(BandMathPreset::Nbr),
                    CatalogMosaicLens::Analytical(BandMathPreset::Ndsi),
                    CatalogMosaicLens::Analytical(BandMathPreset::FalseColorNir),
                ] {
                    let active = cm.lens == lens;
                    if ui
                        .selectable_label(active, egui::RichText::new(lens.label()).small())
                        .clicked()
                        && !active
                    {
                        actions.push(LayerUiAction::edit_raster(
                            layer.id,
                            OverlayEdit::CatalogMosaic(CatalogMosaicEdit::SetLens(lens)),
                        ));
                    }
                }
            });
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("Max cloud").small());
                let mut max_cc = cm.max_cloud_cover;
                if ui
                    .add(
                        egui::Slider::new(&mut max_cc, 0.0..=100.0)
                            .step_by(5.0)
                            .suffix("%")
                            .fixed_decimals(0),
                    )
                    .changed()
                {
                    actions.push(LayerUiAction::edit_raster(
                        layer.id,
                        OverlayEdit::CatalogMosaic(CatalogMosaicEdit::SetMaxCloudCover(max_cc)),
                    ));
                }
            });
            if cm.has_clock_comparison {
                let is_scalar_lens = cm.lens.is_analytical() && cm.band_math.formula.is_scalar();
                ui.horizontal_wrapped(|ui| {
                    ui.label(egui::RichText::new("Compare").small());
                    let modes: &[(&str, CatalogMosaicCompareMode)] = if is_scalar_lens {
                        &[
                            ("Single", CatalogMosaicCompareMode::Single),
                            ("Swipe A↔B", CatalogMosaicCompareMode::EpochSwipe),
                            ("Diff (B−A)", CatalogMosaicCompareMode::ScalarDiff),
                        ]
                    } else {
                        &[
                            ("Single", CatalogMosaicCompareMode::Single),
                            ("Swipe A↔B", CatalogMosaicCompareMode::EpochSwipe),
                            (
                                "Fade A↔B",
                                CatalogMosaicCompareMode::CrossFade { blend_t: 0.5 },
                            ),
                        ]
                    };
                    for &(label, mode) in modes {
                        let active =
                            std::mem::discriminant(&cm.compare) == std::mem::discriminant(&mode);
                        if ui
                            .selectable_label(active, egui::RichText::new(label).small())
                            .clicked()
                            && !active
                        {
                            actions.push(LayerUiAction::edit_raster(
                                layer.id,
                                OverlayEdit::CatalogMosaic(CatalogMosaicEdit::SetCompareMode(mode)),
                            ));
                        }
                    }
                });
                if let CatalogMosaicCompareMode::CrossFade { mut blend_t } = cm.compare {
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new("Fade").small());
                        if ui
                            .add(egui::Slider::new(&mut blend_t, 0.0..=1.0).fixed_decimals(2))
                            .changed()
                        {
                            actions.push(LayerUiAction::edit_raster(
                                layer.id,
                                OverlayEdit::CatalogMosaic(CatalogMosaicEdit::SetBlendT(blend_t)),
                            ));
                        }
                    });
                } else if matches!(cm.compare, CatalogMosaicCompareMode::ScalarDiff) {
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new("Δ Ramp").small());
                        egui::ComboBox::from_id_salt(("cm_diff_cmap", layer.id))
                            .width(108.0)
                            .selected_text(cm.diff_colormap.label())
                            .show_ui(ui, |ui| {
                                for cmap in crate::colormap::ColormapId::ALL {
                                    if ui
                                        .selectable_label(cm.diff_colormap == cmap, cmap.label())
                                        .clicked()
                                        && cm.diff_colormap != cmap
                                    {
                                        actions.push(LayerUiAction::edit_raster(
                                            layer.id,
                                            OverlayEdit::CatalogMosaic(
                                                CatalogMosaicEdit::SetDiffColormap {
                                                    colormap: cmap,
                                                    invert: cm.diff_invert_colormap,
                                                },
                                            ),
                                        ));
                                    }
                                }
                            });
                        let mut inv = cm.diff_invert_colormap;
                        if ui.checkbox(&mut inv, "Inv").changed() {
                            actions.push(LayerUiAction::edit_raster(
                                layer.id,
                                OverlayEdit::CatalogMosaic(CatalogMosaicEdit::SetDiffColormap {
                                    colormap: cm.diff_colormap,
                                    invert: inv,
                                }),
                            ));
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new("Δ Range").small());
                        let mut min = cm.diff_stretch_min;
                        let mut max = cm.diff_stretch_max;
                        let min_changed = ui
                            .add(egui::DragValue::new(&mut min).speed(0.02).fixed_decimals(2))
                            .changed();
                        ui.label("..");
                        let max_changed = ui
                            .add(egui::DragValue::new(&mut max).speed(0.02).fixed_decimals(2))
                            .changed();
                        if (min_changed || max_changed) && max > min {
                            actions.push(LayerUiAction::edit_raster(
                                layer.id,
                                OverlayEdit::CatalogMosaic(
                                    CatalogMosaicEdit::SetDiffStretchRange { min, max },
                                ),
                            ));
                        }
                    });
                }
            }
            if cm.lens.is_analytical() || cm.band_math.scl_mask_enabled {
                show_band_math_controls_with_options(
                    ui,
                    layer.id,
                    &cm.band_math,
                    false,
                    actions,
                    |e| OverlayEdit::CatalogMosaic(CatalogMosaicEdit::BandMath(e)),
                );
            }
        }
    }

    egui::CollapsingHeader::new(egui::RichText::new("CRS & Metadata").small())
        .id_salt(("meta", layer.id))
        .default_open(false)
        .show(ui, |ui| {
            let has_crs_override = matches!(
                &layer.kind,
                LayerSummaryKind::SingleRaster(s) if s.has_crs_override
            );
            let crs_tag = if has_crs_override {
                format!("CRS: {} (override)", layer.crs_label)
            } else {
                format!("CRS: {}", layer.crs_label)
            };
            ui.small(crs_tag);
            ui.small(format!("Radiometry: {}", layer.sample_info));
            if let LayerSummaryKind::SingleRaster(single) = &layer.kind {
                if let Some(ref sci) = single.scientific {
                    if let Some(ref units) = sci.units {
                        ui.small(format!("Units: {units}"));
                    }
                    if let Some(ref vlabel) = single.vertical_geokey_label
                        && sci.units.as_deref() != Some(vlabel.as_str())
                    {
                        ui.small(format!("Vertical: {vlabel}"));
                    }
                    if sci.has_affine_scaling() {
                        ui.small(format!("Scale: {} · Offset: {}", sci.scale, sci.offset));
                    }
                } else if let Some(ref relief) = single.relief
                    && relief.has_affine_scaling()
                {
                    ui.small(format!(
                        "Scale: {} · Offset: {}",
                        relief.scale, relief.offset
                    ));
                }
            }
            match &layer.kind {
                LayerSummaryKind::BandMath(bm) => {
                    let inputs = bm
                        .inputs
                        .iter()
                        .map(|i| i.label.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    ui.small(format!("Sources: {inputs}"));
                }
                LayerSummaryKind::Timeline(tl) => {
                    ui.small(format!("Epochs: {}", tl.epochs.len()));
                }
                LayerSummaryKind::DemMosaic(dm) => {
                    ui.small(format!("Preset: {}", dm.preset.default_title()));
                    if let Some(ref vlabel) = dm.relief.vertical_label {
                        ui.small(format!("Vertical: {vlabel}"));
                    }
                }
                LayerSummaryKind::CatalogMosaic(cm) => {
                    ui.small(format!("Lens: {}", cm.lens.label()));
                    let stream_label = match cm.active_stream_kind {
                        Some(crate::layers::CatalogStreamKind::Visual) => "Visual TCI (1 COG)",
                        Some(crate::layers::CatalogStreamKind::BandMath(_)) => {
                            "Physical BandSet + SCL"
                        }
                        None => "Deferred to basemap (coarse zoom)",
                    };
                    ui.small(format!("Stream: {stream_label}"));
                    let mode_label = match cm.temporal_mode {
                        veldmap_core::clock::SceneTemporalMode::SinglePass => {
                            "Single Pass".to_owned()
                        }
                        veldmap_core::clock::SceneTemporalMode::CloudFreeComposite {
                            window_days,
                        } => format!("Cloud-Free Composite ({window_days} d)"),
                    };
                    ui.small(format!("Temporal mode: {mode_label}"));
                    ui.small(format!("Active date: {}", cm.epoch_b_date));
                    if let Some(ref a) = cm.epoch_a_date {
                        ui.small(format!("Reference date (A): {a}"));
                    }
                    ui.small(format!("Max cloud cover: {:.0}%", cm.max_cloud_cover));
                }
                LayerSummaryKind::SingleRaster(_) => {}
            }
            if let Some(ref url) = layer.remote_url {
                ui.small(format!("URL: {url}"));
            } else if let LayerSummaryKind::SingleRaster(single) = &layer.kind
                && !single.path.as_os_str().is_empty()
            {
                ui.small(format!("Path: {}", single.path.display()));
            }
        });
}

fn show_layer_actions(ui: &mut egui::Ui, layer: &LayerSummary, actions: &mut Vec<LayerUiAction>) {
    ui.horizontal_wrapped(|ui| {
        if let Some(bounds) = layer.footprint
            && ui
                .small_button("Zoom")
                .on_hover_text("Fly camera to layer extent")
                .clicked()
        {
            actions.push(LayerUiAction::ZoomToExtent(bounds));
        }
        if let LayerSummaryKind::SingleRaster(single) = &layer.kind {
            if !layer.is_remote
                && single.can_override_crs
                && ui
                    .small_button("CRS…")
                    .on_hover_text("Override CRS or custom Transverse Mercator parameters")
                    .clicked()
            {
                actions.push(LayerUiAction::OpenCrsPicker(layer.id, layer.name.clone()));
            }
            if !layer.is_remote
                && ui
                    .add_enabled(!single.reloading, egui::Button::new("Reload").small())
                    .on_hover_text("Reload from disk (bypass fingerprint & tile cache)")
                    .clicked()
            {
                actions.push(LayerUiAction::ReloadBypassCache(layer.id));
            }
        }
        if ui
            .small_button("GeoTIFF…")
            .on_hover_text("Export Float32 GeoTIFF (preserving CRS, Band Math, SCL/NoData masks)")
            .clicked()
        {
            actions.push(LayerUiAction::OpenExportGeoTiff(layer.id));
        }
        if ui
            .small_button("Remove")
            .on_hover_text("Remove layer and free VRAM")
            .clicked()
        {
            actions.push(LayerUiAction::edit_raster(layer.id, OverlayEdit::Remove));
        }
    });
}

pub(super) fn show_raster_card(
    ui: &mut egui::Ui,
    layer: &LayerSummary,
    actions: &mut Vec<LayerUiAction>,
) {
    ui.push_id(layer.id, |ui| {
        ui.group(|ui| {
            ui.horizontal(|ui| {
                let mut visible = layer.visible;
                if ui.checkbox(&mut visible, "").changed() {
                    actions.push(LayerUiAction::edit_raster(
                        layer.id,
                        OverlayEdit::SetVisible(visible),
                    ));
                }
                let hover_tip = layer
                    .remote_url
                    .clone()
                    .or_else(|| match &layer.kind {
                        LayerSummaryKind::SingleRaster(s) if !s.path.as_os_str().is_empty() => {
                            Some(s.path.display().to_string())
                        }
                        _ => None,
                    })
                    .unwrap_or_else(|| layer.sample_info.clone());
                ui.add(egui::Label::new(egui::RichText::new(&layer.name).strong()).truncate())
                    .on_hover_text(hover_tip);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(layer.can_move_down, egui::Button::new("↓").small())
                        .on_hover_text("Move layer down")
                        .clicked()
                    {
                        actions.push(LayerUiAction::edit_raster(layer.id, OverlayEdit::MoveDown));
                    }
                    if ui
                        .add_enabled(layer.can_move_up, egui::Button::new("↑").small())
                        .on_hover_text("Move layer up")
                        .clicked()
                    {
                        actions.push(LayerUiAction::edit_raster(layer.id, OverlayEdit::MoveUp));
                    }
                });
            });

            let px_label = match (layer.dimensions(), layer.source_pixel_size_m) {
                (Some((w, h)), Some((mx, my))) => {
                    format!("{w}×{h} · {}", format::format_source_pixel_size(mx, my))
                }
                (Some((w, h)), None) => format!("{w}×{h}"),
                (None, Some((mx, my))) => format::format_source_pixel_size(mx, my),
                (None, None) => String::new(),
            };
            let reloading = layer.is_reloading();
            let mosaic_loading = matches!(
                &layer.kind,
                LayerSummaryKind::DemMosaic(dm) if dm.loading_geocells > 0
            ) || matches!(
                &layer.kind,
                LayerSummaryKind::CatalogMosaic(cm)
                    if cm.loading_scenes > 0 || cm.discovering_pages > 0 || cm.hydrating_items > 0
            );
            let is_loading = reloading
                || (layer.visible && (layer.pass_active || layer.in_flight > 0 || mosaic_loading));
            ui.horizontal(|ui| {
                if let LayerSummaryKind::BandMath(ref bm) = layer.kind {
                    ui.colored_label(
                        BADGE_RECIPE_COLOR,
                        egui::RichText::new(&bm.recipe_label).small().strong(),
                    );
                } else if let LayerSummaryKind::Timeline(ref tl) = layer.kind {
                    ui.colored_label(
                        BADGE_RECIPE_COLOR,
                        egui::RichText::new(format!("Timeline ({})", tl.epochs.len()))
                            .small()
                            .strong(),
                    );
                } else if matches!(layer.kind, LayerSummaryKind::DemMosaic(_)) {
                    ui.colored_label(
                        BADGE_RECIPE_COLOR,
                        egui::RichText::new("Global DEM").small().strong(),
                    );
                } else if let LayerSummaryKind::CatalogMosaic(ref cm) = layer.kind {
                    ui.colored_label(
                        BADGE_RECIPE_COLOR,
                        egui::RichText::new(format!("Live S2 · {}", cm.lens.label()))
                            .small()
                            .strong(),
                    );
                }
                if layer.is_remote {
                    ui.colored_label(
                        BADGE_CLOUD_COLOR,
                        egui::RichText::new("Cloud COG").small().strong(),
                    );
                }
                if !px_label.is_empty() {
                    ui.weak(egui::RichText::new(px_label).small());
                }
                if reloading {
                    ui.weak(egui::RichText::new("· reloading…").small());
                } else if is_loading {
                    ui.weak(egui::RichText::new("· loading…").small());
                }
            });

            if is_loading {
                paint_loading_shimmer(ui);
            }

            show_layer_status_banners(ui, layer);
            show_layer_controls(ui, layer, actions);
            show_layer_actions(ui, layer, actions);
        });
    });
    ui.add_space(4.0);
}
