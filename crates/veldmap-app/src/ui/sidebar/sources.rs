//! Compact Source & Overlay checkbox rows with inline progressive-disclosure
//! chevrons (`▸ Contrast & Scale`, `▸ Raw Bands / QA / CRS`, `▸ Style & Labels`)
//! for the Lenses & Sources Sidebar.

use eframe::egui;
use veldmap_core::tile::BandKey;

use crate::basemap::{XyzOverlayEdit, XyzOverlaySummary};
use crate::format;
use crate::layers::{
    CatalogMosaicCompareMode, CatalogMosaicEdit, DemMosaicEdit, LayerBandOption, LayerId,
    LayerSummary, LayerSummaryKind, LocalBandRoleOverride, LocalLensSummary, OverlayEdit,
    SingleRasterEdit, SingleRasterSummary,
};
use crate::ui::layers::band_math_card::{
    show_band_math_controls, show_band_math_controls_with_options, show_qa_mask_controls,
};
use crate::ui::layers::style_controls::{
    show_categorical_controls, show_nodata_override_controls, show_relief_controls,
    show_relief_controls_with, show_scientific_controls,
};
use crate::ui::layers::timeline_card::show_timeline_controls;
use crate::ui::layers::timeline_compare::{
    DiffRampControls, show_cross_fade_slider, show_diff_colormap_and_stretch,
};
use crate::ui::layers::vector_card::show_style_and_label_controls;
use crate::ui::layers::{EditPersist, LayerUiAction};
use crate::ui::widgets::{show_opacity_slider, track_response_drag_commit};
use crate::ui::{BADGE_CLOUD_COLOR, BADGE_RECIPE_COLOR, ERROR_TEXT_COLOR, WARN_TEXT_COLOR};
use crate::vectors::{VectorEdit, VectorFormatKind, VectorLayerSummary};

use super::SidebarAction;

const LOCAL_ROLE_SLOTS: [(&str, &str); 7] = [
    ("red", "Red"),
    ("green", "Green"),
    ("blue", "Blue"),
    ("nir", "NIR"),
    ("rededge1", "RedEdge"),
    ("swir16", "SWIR1"),
    ("swir22", "SWIR2"),
];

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
    sidebar_actions: &mut Vec<SidebarAction>,
) {
    let band_choices = distinct_data_band_choices(&single.band_options);
    if band_choices.len() < 2 {
        return;
    }
    let ll: &LocalLensSummary = &single.local_lens;
    ui.separator();
    ui.label(
        egui::RichText::new("Multispectral Band Roles")
            .small()
            .strong(),
    );
    for &(role_key, role_label) in &LOCAL_ROLE_SLOTS {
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
                .width(142.0)
                .show_ui(ui, |ui| {
                    for (bk, lbl) in &band_choices {
                        let sel = current_band == Some(*bk);
                        if ui.selectable_label(sel, lbl).clicked() && !sel {
                            sidebar_actions.push(SidebarAction::SetLocalBandRoleOverride {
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
}

fn show_single_raster_source(
    ui: &mut egui::Ui,
    layer: &LayerSummary,
    single: &SingleRasterSummary,
    layer_actions: &mut Vec<LayerUiAction>,
    sidebar_actions: &mut Vec<SidebarAction>,
) {
    let id = layer.id;
    ui.push_id(("src_single", id), |ui| {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal(|ui| {
                let mut visible = layer.visible;
                if ui.checkbox(&mut visible, "").changed() {
                    layer_actions.push(LayerUiAction::edit_raster(
                        id,
                        OverlayEdit::SetVisible(visible),
                    ));
                }
                ui.add(egui::Label::new(egui::RichText::new(&layer.name).strong()).truncate())
                    .on_hover_text(
                        layer
                            .remote_url
                            .as_deref()
                            .unwrap_or_else(|| single.path.to_str().unwrap_or(&layer.sample_info)),
                    );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("×").on_hover_text("Remove layer").clicked() {
                        layer_actions.push(LayerUiAction::edit_raster(id, OverlayEdit::Remove));
                    }
                    if let Some(bounds) = layer.footprint
                        && ui
                            .small_button("Zoom")
                            .on_hover_text("Fly camera to layer extent")
                            .clicked()
                    {
                        layer_actions.push(LayerUiAction::ZoomToExtent(bounds));
                    }
                });
            });

            ui.horizontal(|ui| {
                if let Some(lens_lbl) = single.local_lens.active_recipe_label.as_deref() {
                    ui.colored_label(
                        BADGE_RECIPE_COLOR,
                        egui::RichText::new(lens_lbl).small().strong(),
                    );
                }
                if layer.is_remote {
                    ui.colored_label(
                        BADGE_CLOUD_COLOR,
                        egui::RichText::new("COG").small().strong(),
                    );
                }
                if let Some((mx, my)) = layer.source_pixel_size_m {
                    ui.weak(egui::RichText::new(format::format_source_pixel_size(mx, my)).small());
                }
                if single.reloading {
                    ui.weak(egui::RichText::new("· reloading…").small());
                } else if layer.visible && (layer.pass_active || layer.in_flight > 0) {
                    ui.weak(egui::RichText::new("· loading…").small());
                }
            });

            if let Some(err) = &layer.last_error {
                ui.colored_label(ERROR_TEXT_COLOR, egui::RichText::new(err).small());
            }

            // Inline progressive disclosure 1: Contrast & Scale
            egui::CollapsingHeader::new(egui::RichText::new("Contrast & Scale").small())
                .id_salt(("src_contrast", id))
                .default_open(false)
                .show(ui, |ui| {
                    if let Some((opacity, commit)) =
                        show_opacity_slider(ui, ("src_raster_op", id), layer.opacity)
                    {
                        layer_actions.push(LayerUiAction::edit_raster_drag(
                            id,
                            OverlayEdit::SetOpacity(opacity),
                            commit,
                        ));
                    }
                    if let Some(ref lens_bm) = single.local_lens.style {
                        show_band_math_controls_with_options(
                            ui,
                            id,
                            lens_bm,
                            true,
                            true,
                            layer_actions,
                            |bm_edit| {
                                OverlayEdit::SingleRaster(SingleRasterEdit::LocalLensStyle(bm_edit))
                            },
                        );
                    } else if let Some(ref sci) = single.scientific {
                        show_scientific_controls(ui, id, sci, layer_actions);
                    } else if let Some(ref relief) = single.relief {
                        show_relief_controls(ui, id, relief, layer_actions);
                    } else if let Some(cat) = single.categorical {
                        show_categorical_controls(ui, id, cat, layer_actions);
                    }
                });

            // Inline progressive disclosure 2: Raw Bands / QA / CRS
            egui::CollapsingHeader::new(egui::RichText::new("Raw Bands / QA / CRS").small())
                .id_salt(("src_raw_crs", id))
                .default_open(false)
                .show(ui, |ui| {
                    if single.band_options.len() > 1 {
                        let is_selected = |opt: &LayerBandOption| {
                            opt.track == single.active_track
                                && opt.spec.band == single.active_spec.band
                        };
                        let current_label = single
                            .band_options
                            .iter()
                            .find(|opt| is_selected(opt))
                            .map_or("Display (RGB)", |opt| opt.label.as_str());
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("Band").small());
                            egui::ComboBox::from_id_salt(("src_band_sel", id))
                                .selected_text(egui::RichText::new(current_label).small())
                                .width(156.0)
                                .show_ui(ui, |ui| {
                                    for opt in &single.band_options {
                                        let sel = is_selected(opt);
                                        if ui.selectable_label(sel, &opt.label).clicked() && !sel {
                                            layer_actions
                                                .push(LayerUiAction::SetStream(id, opt.spec));
                                        }
                                    }
                                });
                        });
                    }

                    show_local_band_role_overrides(ui, id, single, sidebar_actions);

                    show_nodata_override_controls(
                        ui,
                        id,
                        single.nodata_override,
                        single.source_nodata,
                        single.scientific.is_none()
                            && single.relief.is_none()
                            && single.categorical.is_none(),
                        layer_actions,
                        OverlayEdit::SingleRaster,
                    );

                    ui.separator();
                    let crs_tag = if single.has_crs_override {
                        format!("CRS: {} (override)", layer.crs_label)
                    } else {
                        format!("CRS: {}", layer.crs_label)
                    };
                    ui.small(crs_tag);
                    ui.small(format!("Radiometry: {}", layer.sample_info));
                    if let Some(warn) = &layer.datum_warning {
                        ui.colored_label(WARN_TEXT_COLOR, egui::RichText::new(warn).small());
                    }

                    ui.horizontal_wrapped(|ui| {
                        if !layer.is_remote
                            && single.can_override_crs
                            && ui.small_button("CRS…").clicked()
                        {
                            layer_actions
                                .push(LayerUiAction::OpenCrsPicker(id, layer.name.clone()));
                        }
                        if !layer.is_remote
                            && ui
                                .add_enabled(!single.reloading, egui::Button::new("Reload").small())
                                .clicked()
                        {
                            layer_actions.push(LayerUiAction::ReloadBypassCache(id));
                        }
                        if ui.small_button("GeoTIFF…").clicked() {
                            layer_actions.push(LayerUiAction::OpenExportGeoTiff(id));
                        }
                    });
                });
        });
    });
}

fn show_satellite_or_composite_source(
    ui: &mut egui::Ui,
    layer: &LayerSummary,
    layer_actions: &mut Vec<LayerUiAction>,
) {
    let id = layer.id;
    ui.push_id(("src_sat", id), |ui| {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal(|ui| {
                let mut visible = layer.visible;
                if ui.checkbox(&mut visible, "").changed() {
                    layer_actions.push(LayerUiAction::edit_raster(
                        id,
                        OverlayEdit::SetVisible(visible),
                    ));
                }
                ui.add(egui::Label::new(egui::RichText::new(&layer.name).strong()).truncate())
                    .on_hover_text(&layer.sample_info);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("×").on_hover_text("Remove layer").clicked() {
                        layer_actions.push(LayerUiAction::edit_raster(id, OverlayEdit::Remove));
                    }
                    if let Some(bounds) = layer.footprint
                        && ui.small_button("Zoom").clicked()
                    {
                        layer_actions.push(LayerUiAction::ZoomToExtent(bounds));
                    }
                });
            });

            ui.horizontal(|ui| match &layer.kind {
                LayerSummaryKind::CatalogMosaic(cm) => {
                    ui.colored_label(
                        BADGE_RECIPE_COLOR,
                        egui::RichText::new(format!("Live S2 · {}", cm.lens.label()))
                            .small()
                            .strong(),
                    );
                    if cm.too_coarse {
                        ui.colored_label(WARN_TEXT_COLOR, egui::RichText::new("Zoom in").small());
                    } else {
                        ui.weak(
                            egui::RichText::new(format!(
                                "{} open · {} MGRS",
                                cm.visible_open_scenes, cm.visible_mgrs_count
                            ))
                            .small(),
                        );
                    }
                }
                LayerSummaryKind::Timeline(tl) => {
                    ui.colored_label(
                        BADGE_RECIPE_COLOR,
                        egui::RichText::new(format!("Timeline ({})", tl.epochs.len()))
                            .small()
                            .strong(),
                    );
                }
                LayerSummaryKind::BandMath(bm) => {
                    ui.colored_label(
                        BADGE_RECIPE_COLOR,
                        egui::RichText::new(&bm.recipe_label).small().strong(),
                    );
                }
                LayerSummaryKind::DemMosaic(_) => {
                    ui.colored_label(
                        BADGE_RECIPE_COLOR,
                        egui::RichText::new("Global DEM").small().strong(),
                    );
                }
                LayerSummaryKind::SingleRaster(_) => {}
            });

            // Inline progressive disclosure 1: Contrast & Scale
            egui::CollapsingHeader::new(egui::RichText::new("Contrast & Scale").small())
                .id_salt(("src_sat_contrast", id))
                .default_open(false)
                .show(ui, |ui| {
                    if let Some((opacity, commit)) =
                        show_opacity_slider(ui, ("src_sat_op", id), layer.opacity)
                    {
                        layer_actions.push(LayerUiAction::edit_raster_drag(
                            id,
                            OverlayEdit::SetOpacity(opacity),
                            commit,
                        ));
                    }
                    match &layer.kind {
                        LayerSummaryKind::CatalogMosaic(cm) => {
                            let is_scalar_diff = cm.has_clock_comparison
                                && matches!(cm.compare, CatalogMosaicCompareMode::ScalarDiff);
                            if cm.has_clock_comparison {
                                if let CatalogMosaicCompareMode::CrossFade { blend_t } = cm.compare
                                {
                                    show_cross_fade_slider(
                                        ui,
                                        id,
                                        "src_cm_blend_t",
                                        blend_t,
                                        layer_actions,
                                        |t| {
                                            OverlayEdit::CatalogMosaic(
                                                CatalogMosaicEdit::SetBlendT(t),
                                            )
                                        },
                                    );
                                } else if is_scalar_diff {
                                    show_diff_colormap_and_stretch(
                                        ui,
                                        id,
                                        DiffRampControls {
                                            cmap_salt: "src_cm_diff_cmap",
                                            stretch_salt: "src_cm_diff_stretch",
                                            colormap: cm.diff_colormap,
                                            invert_colormap: cm.diff_invert_colormap,
                                            stretch_min: cm.diff_stretch_min,
                                            stretch_max: cm.diff_stretch_max,
                                        },
                                        layer_actions,
                                        |colormap, invert| {
                                            OverlayEdit::CatalogMosaic(
                                                CatalogMosaicEdit::SetDiffColormap {
                                                    colormap,
                                                    invert,
                                                },
                                            )
                                        },
                                        |min, max| {
                                            OverlayEdit::CatalogMosaic(
                                                CatalogMosaicEdit::SetDiffStretchRange { min, max },
                                            )
                                        },
                                    );
                                }
                            }
                            if cm.lens.is_analytical() || cm.band_math.qa_mask_enabled {
                                // QA controls live exclusively under `▸ Raw Bands / QA / CRS`
                                // to avoid rendering duplicate QA checkboxes on the same card.
                                show_band_math_controls_with_options(
                                    ui,
                                    id,
                                    &cm.band_math,
                                    !is_scalar_diff,
                                    false,
                                    layer_actions,
                                    |e| OverlayEdit::CatalogMosaic(CatalogMosaicEdit::BandMath(e)),
                                );
                            }
                        }
                        LayerSummaryKind::BandMath(bm) => {
                            show_band_math_controls(ui, id, bm, layer_actions);
                        }
                        LayerSummaryKind::Timeline(tl) => {
                            show_timeline_controls(ui, id, tl, layer_actions);
                        }
                        LayerSummaryKind::DemMosaic(dm) => {
                            show_relief_controls_with(ui, id, &dm.relief, layer_actions, |e| {
                                OverlayEdit::DemMosaic(DemMosaicEdit::Relief(e))
                            });
                        }
                        LayerSummaryKind::SingleRaster(_) => {}
                    }
                });

            // Inline progressive disclosure 2: Raw Bands / QA / CRS
            egui::CollapsingHeader::new(egui::RichText::new("Raw Bands / QA / CRS").small())
                .id_salt(("src_sat_raw_crs", id))
                .default_open(false)
                .show(ui, |ui| {
                    ui.small(format!("CRS: {}", layer.crs_label));
                    ui.small(format!("Info: {}", layer.sample_info));
                    match &layer.kind {
                        LayerSummaryKind::CatalogMosaic(cm) => {
                            ui.horizontal(|ui| {
                                ui.label(egui::RichText::new("Max cloud").small());
                                let mut max_cc = cm.max_cloud_cover;
                                let r = ui.add(
                                    egui::Slider::new(&mut max_cc, 0.0..=100.0)
                                        .step_by(5.0)
                                        .suffix("%")
                                        .fixed_decimals(0),
                                );
                                if let Some(commit) =
                                    track_response_drag_commit(ui, ("src_cm_cc", id), &r)
                                        .into_commit()
                                {
                                    layer_actions.push(LayerUiAction::edit_raster_drag(
                                        id,
                                        OverlayEdit::CatalogMosaic(
                                            CatalogMosaicEdit::SetMaxCloudCover(max_cc),
                                        ),
                                        commit,
                                    ));
                                }
                            });
                            if cm.band_math.has_qa {
                                let mut wrap =
                                    |e| OverlayEdit::CatalogMosaic(CatalogMosaicEdit::BandMath(e));
                                show_qa_mask_controls(
                                    ui,
                                    id,
                                    &cm.band_math,
                                    layer_actions,
                                    &mut wrap,
                                );
                            }
                            if (cm.last_error.is_some() || cm.failed_scenes > 0)
                                && ui.small_button("Retry Failed Scenes").clicked()
                            {
                                layer_actions.push(LayerUiAction::edit_raster(
                                    id,
                                    OverlayEdit::CatalogMosaic(CatalogMosaicEdit::RetryFailed),
                                ));
                            }
                        }
                        LayerSummaryKind::BandMath(bm) => {
                            for input in &bm.inputs {
                                ui.weak(
                                    egui::RichText::new(format!(
                                        "{}: {}",
                                        input.slot_name, input.label
                                    ))
                                    .small(),
                                );
                            }
                        }
                        _ => {}
                    }
                    if ui.small_button("Export Float32 GeoTIFF…").clicked() {
                        layer_actions.push(LayerUiAction::OpenExportGeoTiff(id));
                    }
                });
        });
    });
}

fn show_xyz_overlay_source(
    ui: &mut egui::Ui,
    ov: &XyzOverlaySummary,
    idx: usize,
    total: usize,
    layer_actions: &mut Vec<LayerUiAction>,
) {
    ui.push_id(("src_xyz", ov.id.0), |ui| {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal(|ui| {
                let mut visible = ov.visible;
                if ui.checkbox(&mut visible, "").changed() {
                    layer_actions.push(LayerUiAction::EditXyzOverlay {
                        id: ov.id,
                        edit: XyzOverlayEdit::SetVisible(visible),
                        persist: EditPersist::OnChange,
                    });
                }
                ui.add(egui::Label::new(egui::RichText::new(&ov.name).strong()).truncate());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("×").clicked() {
                        layer_actions.push(LayerUiAction::EditXyzOverlay {
                            id: ov.id,
                            edit: XyzOverlayEdit::Remove,
                            persist: EditPersist::OnChange,
                        });
                    }
                    if ui
                        .add_enabled(idx > 0, egui::Button::new("↓").small())
                        .clicked()
                    {
                        layer_actions.push(LayerUiAction::EditXyzOverlay {
                            id: ov.id,
                            edit: XyzOverlayEdit::MoveDown,
                            persist: EditPersist::OnChange,
                        });
                    }
                    if ui
                        .add_enabled(idx + 1 < total, egui::Button::new("↑").small())
                        .clicked()
                    {
                        layer_actions.push(LayerUiAction::EditXyzOverlay {
                            id: ov.id,
                            edit: XyzOverlayEdit::MoveUp,
                            persist: EditPersist::OnChange,
                        });
                    }
                });
            });

            if let Some((opacity, commit)) =
                show_opacity_slider(ui, ("src_xyz_op", ov.id.0), ov.opacity)
            {
                layer_actions.push(LayerUiAction::EditXyzOverlay {
                    id: ov.id,
                    edit: XyzOverlayEdit::SetOpacity(opacity),
                    persist: EditPersist::OnCommit(commit),
                });
            }

            if ov.status.offline || ov.status.failed_count > 0 {
                ui.horizontal(|ui| {
                    ui.colored_label(WARN_TEXT_COLOR, egui::RichText::new("Tile error").small());
                    if ui.small_button("Retry").clicked() {
                        layer_actions.push(LayerUiAction::EditXyzOverlay {
                            id: ov.id,
                            edit: XyzOverlayEdit::Retry,
                            persist: EditPersist::OnCommit(false),
                        });
                    }
                });
            }
        });
    });
}

fn show_vector_source(
    ui: &mut egui::Ui,
    vec_layer: &VectorLayerSummary,
    layer_actions: &mut Vec<LayerUiAction>,
) {
    ui.push_id(("src_vec", vec_layer.id), |ui| {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal(|ui| {
                let mut visible = vec_layer.visible;
                if ui.checkbox(&mut visible, "").changed() {
                    layer_actions.push(LayerUiAction::edit_vector(
                        vec_layer.id,
                        VectorEdit::SetVisible(visible),
                    ));
                }
                let swatch = egui::Color32::from_rgb(
                    vec_layer.color_rgb[0],
                    vec_layer.color_rgb[1],
                    vec_layer.color_rgb[2],
                );
                let (rect, _) = ui.allocate_exact_size(egui::vec2(9.0, 9.0), egui::Sense::hover());
                ui.painter().rect_filled(rect, 2.0, swatch);
                let tip = if vec_layer.format == VectorFormatKind::DrawnAoi {
                    "Drawn AOI".to_owned()
                } else {
                    vec_layer.path.display().to_string()
                };
                ui.add(egui::Label::new(egui::RichText::new(&vec_layer.name).strong()).truncate())
                    .on_hover_text(tip);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("×").clicked() {
                        layer_actions
                            .push(LayerUiAction::edit_vector(vec_layer.id, VectorEdit::Remove));
                    }
                    if let Some(bounds) = vec_layer.footprint
                        && ui.small_button("Zoom").clicked()
                    {
                        layer_actions.push(LayerUiAction::ZoomToExtent(bounds));
                    }
                });
            });

            ui.weak(
                egui::RichText::new(format!(
                    "{} · {} features",
                    vec_layer.format.label(),
                    vec_layer.feature_count
                ))
                .small(),
            );

            egui::CollapsingHeader::new(egui::RichText::new("Style & Labels").small())
                .id_salt(("src_vec_style", vec_layer.id))
                .default_open(false)
                .show(ui, |ui| {
                    if let Some((opacity, commit)) =
                        show_opacity_slider(ui, ("src_vec_op", vec_layer.id), vec_layer.opacity)
                    {
                        layer_actions.push(LayerUiAction::edit_vector_drag(
                            vec_layer.id,
                            VectorEdit::SetOpacity(opacity),
                            commit,
                        ));
                    }
                    show_style_and_label_controls(ui, vec_layer, layer_actions);
                    ui.horizontal_wrapped(|ui| {
                        if vec_layer.has_polygons {
                            let mut outline_only = vec_layer.outline_only;
                            if ui.checkbox(&mut outline_only, "Outline only").changed() {
                                layer_actions.push(LayerUiAction::edit_vector(
                                    vec_layer.id,
                                    VectorEdit::SetOutlineOnly(outline_only),
                                ));
                            }
                            if ui.small_button("STAC AOI").clicked() {
                                layer_actions.push(LayerUiAction::UseVectorAsStacAoi(vec_layer.id));
                            }
                            if ui.small_button("Zonal Stats").clicked() {
                                layer_actions.push(LayerUiAction::AnalyzeVectorAoi(vec_layer.id));
                            }
                        }
                    });
                });
        });
    });
}

/// Render the grouped **Sources & Overlays** checklist section inside the
/// Lenses & Sources Sidebar (excluding the pinned Terrain Drape `DemMosaic`,
/// which is surfaced in its own dedicated modifier card).
pub(super) fn show_sources_section(
    ui: &mut egui::Ui,
    layers: &[LayerSummary],
    vectors: &[VectorLayerSummary],
    xyz_overlays: &[XyzOverlaySummary],
    xyz_profile_names: &[String],
    layer_actions: &mut Vec<LayerUiAction>,
    sidebar_actions: &mut Vec<SidebarAction>,
) {
    ui.horizontal_wrapped(|ui| {
        ui.strong("Sources & Overlays");
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .small_button("+ AOI")
                .on_hover_text("Draw a polygon AOI on the globe")
                .clicked()
            {
                layer_actions.push(LayerUiAction::DrawPolygonAoi);
            }
            if xyz_profile_names.is_empty() {
                if ui
                    .small_button("+ XYZ…")
                    .on_hover_text("Configure a named BYOK XYZ/TMS profile in Settings")
                    .clicked()
                {
                    layer_actions.push(LayerUiAction::OpenXyzOverlaySettings);
                }
            } else {
                ui.menu_button("+ XYZ", |ui| {
                    for name in xyz_profile_names {
                        if ui.button(name).clicked() {
                            layer_actions
                                .push(LayerUiAction::AddXyzOverlayFromProfile(name.clone()));
                            ui.close();
                        }
                    }
                    ui.separator();
                    if ui.button("Manage BYOK Profiles…").clicked() {
                        layer_actions.push(LayerUiAction::OpenXyzOverlaySettings);
                        ui.close();
                    }
                });
            }
            if ui
                .small_button("Open…")
                .on_hover_text("Open local GeoTIFF, PNG/JPEG, GeoJSON, GeoPackage, or Shapefile")
                .clicked()
            {
                layer_actions.push(LayerUiAction::OpenFileDialog);
            }
        });
    });

    let non_drape_rasters: Vec<&LayerSummary> = layers
        .iter()
        .rev()
        .filter(|l| {
            !matches!(
                &l.kind,
                LayerSummaryKind::DemMosaic(dm) if dm.terrain_drape
            )
        })
        .collect();

    if non_drape_rasters.is_empty() && xyz_overlays.is_empty() && vectors.is_empty() {
        ui.weak(
            egui::RichText::new(
                "Pick a starter Site above, click a Lens to stream Sentinel-2 L2A, or drop local rasters/vectors onto the globe.",
            )
            .small(),
        );
        return;
    }

    for layer in non_drape_rasters {
        match &layer.kind {
            LayerSummaryKind::SingleRaster(single) => {
                show_single_raster_source(ui, layer, single, layer_actions, sidebar_actions);
            }
            _ => {
                show_satellite_or_composite_source(ui, layer, layer_actions);
            }
        }
    }

    if !xyz_overlays.is_empty() {
        ui.add_space(2.0);
        ui.weak(egui::RichText::new("Transparent Map Overlays (XYZ)").small());
        let total = xyz_overlays.len();
        for (idx, ov) in xyz_overlays.iter().enumerate().rev() {
            show_xyz_overlay_source(ui, ov, idx, total, layer_actions);
        }
    }

    if !vectors.is_empty() {
        ui.add_space(2.0);
        ui.weak(egui::RichText::new("Vector Boundaries & AOIs").small());
        for vec_layer in vectors.iter().rev() {
            show_vector_source(ui, vec_layer, layer_actions);
        }
    }
}
