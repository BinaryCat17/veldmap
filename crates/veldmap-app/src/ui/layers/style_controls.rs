//! Scientific (`R32Float` stretch, colormap), categorical (`R8Uint`/`R16Uint`
//! palette), and analytical terrain relief (`Hillshade`, `Slope`, `Aspect`)
//! styling controls for raster layer cards.

use eframe::egui;

use crate::colormap::{CategoricalPaletteId, ColormapId};
use crate::layers::{
    CategoricalSummary, LayerBandOption, LayerId, OverlayEdit, ReliefEdit, ReliefSummary,
    ScientificSummary, SingleRasterEdit, SingleRasterSummary, StretchPreset, TrackKind,
};
use crate::terrain::{
    MAX_SLOPE_MAX_DEG, MAX_Z_FACTOR, MIN_SLOPE_MAX_DEG, MIN_Z_FACTOR, ReliefBlendMode, ReliefMode,
};
use crate::ui::widgets::{DragCommit, track_drag_commit, track_response_drag_commit};

use super::LayerUiAction;
use super::histogram::paint_interactive_histogram;

/// Shared `Ramp` ComboBox + `Inv` checkbox reused across scientific single-band,
/// scalar Band Math, and temporal diff layer cards.
pub(super) fn show_colormap_picker(
    ui: &mut egui::Ui,
    id_salt: (&str, LayerId),
    colormap: ColormapId,
    invert_colormap: bool,
    mut on_change: impl FnMut(ColormapId, bool),
) {
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Ramp").small());
        let mut cmap = colormap;
        egui::ComboBox::from_id_salt(id_salt)
            .selected_text(egui::RichText::new(cmap.label()).small())
            .width(114.0)
            .show_ui(ui, |ui| {
                for opt in ColormapId::ALL {
                    if ui.selectable_value(&mut cmap, opt, opt.label()).clicked() {
                        on_change(opt, invert_colormap);
                    }
                }
            });
        let mut invert = invert_colormap;
        if ui
            .checkbox(&mut invert, egui::RichText::new("Inv").small())
            .changed()
        {
            on_change(colormap, invert);
        }
    });
}

pub(super) enum MinMaxEvent {
    None,
    Drag { min: f64, max: f64, commit: bool },
    Reset,
}

/// Shared `Min`/`Max` `DragValue` row with `track_drag_commit` and optional
/// `Reset` button reused across scientific and Band Math layer cards.
pub(super) fn show_min_max_drag(
    ui: &mut egui::Ui,
    drag_salt: (&str, LayerId),
    lo: f64,
    hi: f64,
    reset_tooltip: Option<&str>,
) -> MinMaxEvent {
    show_min_max_drag_labeled(ui, drag_salt, None, lo, hi, reset_tooltip)
}

/// Shared `Min`/`Max` `DragValue` row with an optional leading channel label
/// (e.g., `R`, `G`, `B`) and optional `Reset` button.
pub(super) fn show_min_max_drag_labeled(
    ui: &mut egui::Ui,
    drag_salt: (&str, LayerId),
    prefix: Option<(&str, egui::Color32)>,
    mut lo: f64,
    mut hi: f64,
    reset_tooltip: Option<&str>,
) -> MinMaxEvent {
    let speed = ((hi - lo).abs() * 0.005).max(1e-4);
    let drag_id = ui.scope_id().with(drag_salt);
    let mut event = MinMaxEvent::None;
    ui.horizontal(|ui| {
        if let Some((lbl, color)) = prefix {
            ui.label(egui::RichText::new(lbl).small().strong().color(color));
        }
        ui.label(egui::RichText::new("Min").small());
        let r_lo = ui.add(egui::DragValue::new(&mut lo).speed(speed).max_decimals(4));
        ui.label(egui::RichText::new("Max").small());
        let r_hi = ui.add(egui::DragValue::new(&mut hi).speed(speed).max_decimals(4));
        if let Some(tip) = reset_tooltip
            && ui.small_button("Reset").on_hover_text(tip).clicked()
        {
            event = MinMaxEvent::Reset;
            return;
        }
        match track_drag_commit(
            ui,
            drag_id,
            r_lo.changed() || r_hi.changed(),
            r_lo.dragged() || r_hi.dragged(),
            r_lo.drag_stopped() || r_hi.drag_stopped(),
        ) {
            DragCommit::None => {}
            DragCommit::Preview => {
                event = MinMaxEvent::Drag {
                    min: lo,
                    max: hi,
                    commit: false,
                };
            }
            DragCommit::Commit => {
                event = MinMaxEvent::Drag {
                    min: lo,
                    max: hi,
                    commit: true,
                };
            }
        }
    });
    event
}

pub(in crate::ui) fn show_scientific_controls(
    ui: &mut egui::Ui,
    layer_id: LayerId,
    sci: &ScientificSummary,
    actions: &mut Vec<LayerUiAction>,
) {
    show_scientific_controls_with(ui, layer_id, sci, actions, OverlayEdit::SingleRaster);
}

pub(super) fn show_scientific_controls_with(
    ui: &mut egui::Ui,
    layer_id: LayerId,
    sci: &ScientificSummary,
    actions: &mut Vec<LayerUiAction>,
    mut wrap_edit: impl FnMut(SingleRasterEdit) -> OverlayEdit,
) {
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Stretch").small());
        let mut preset = sci.preset;
        egui::ComboBox::from_id_salt(("stretch_preset", layer_id))
            .selected_text(egui::RichText::new(preset.label()).small())
            .width(128.0)
            .show_ui(ui, |ui| {
                for opt in StretchPreset::ALL {
                    if ui.selectable_value(&mut preset, opt, opt.label()).clicked() {
                        actions.push(LayerUiAction::edit_raster(
                            layer_id,
                            wrap_edit(SingleRasterEdit::StretchPreset(opt)),
                        ));
                    }
                }
            });
    });

    show_colormap_picker(
        ui,
        ("colormap", layer_id),
        sci.colormap,
        sci.invert_colormap,
        |colormap, invert| {
            actions.push(LayerUiAction::edit_raster(
                layer_id,
                wrap_edit(SingleRasterEdit::Colormap { colormap, invert }),
            ));
        },
    );

    if let MinMaxEvent::Drag { min, max, commit } =
        show_min_max_drag(ui, ("stretch_drag_dirty", layer_id), sci.min, sci.max, None)
    {
        actions.push(LayerUiAction::edit_raster_drag(
            layer_id,
            wrap_edit(SingleRasterEdit::StretchRange { min, max }),
            commit,
        ));
    }

    paint_interactive_histogram(ui, layer_id, sci, actions, wrap_edit);
}

pub(in crate::ui) fn show_categorical_controls(
    ui: &mut egui::Ui,
    layer_id: LayerId,
    cat: CategoricalSummary,
    actions: &mut Vec<LayerUiAction>,
) {
    show_categorical_controls_with(ui, layer_id, cat, actions, OverlayEdit::SingleRaster);
}

pub(super) fn show_categorical_controls_with(
    ui: &mut egui::Ui,
    layer_id: LayerId,
    cat: CategoricalSummary,
    actions: &mut Vec<LayerUiAction>,
    mut wrap_edit: impl FnMut(SingleRasterEdit) -> OverlayEdit,
) {
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Palette").small());
        let mut pal = cat.palette;
        egui::ComboBox::from_id_salt(("cat_palette", layer_id))
            .selected_text(egui::RichText::new(pal.label()).small())
            .width(136.0)
            .show_ui(ui, |ui| {
                for opt in CategoricalPaletteId::ALL {
                    if opt == CategoricalPaletteId::SourceColorMap && !cat.has_source_color_map {
                        continue;
                    }
                    if ui.selectable_value(&mut pal, opt, opt.label()).clicked() {
                        actions.push(LayerUiAction::edit_raster(
                            layer_id,
                            wrap_edit(SingleRasterEdit::CategoricalPalette(opt)),
                        ));
                    }
                }
            });
    });
    if let Some(nd) = cat.nodata_value {
        ui.weak(egui::RichText::new(format!("Nodata class: {nd}")).small());
    }
}

struct ReliefSliderSpec<'a> {
    label: &'a str,
    salt: &'a str,
    value: f32,
    range: std::ops::RangeInclusive<f32>,
    logarithmic: bool,
    decimals: usize,
    suffix: &'a str,
}

fn show_relief_slider(
    ui: &mut egui::Ui,
    layer_id: LayerId,
    mut spec: ReliefSliderSpec<'_>,
    actions: &mut Vec<LayerUiAction>,
    make_edit: impl FnOnce(f32) -> ReliefEdit,
    wrap_edit: &impl Fn(ReliefEdit) -> OverlayEdit,
) {
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new(spec.label).small());
        let resp = ui.add(
            egui::Slider::new(&mut spec.value, spec.range)
                .logarithmic(spec.logarithmic)
                .fixed_decimals(spec.decimals)
                .suffix(spec.suffix),
        );
        if let Some(commit) =
            track_response_drag_commit(ui, (spec.salt, layer_id), &resp).into_commit()
        {
            actions.push(LayerUiAction::edit_raster_drag(
                layer_id,
                wrap_edit(make_edit(spec.value)),
                commit,
            ));
        }
    });
}

/// Terrain relief (`Hillshade`, `Slope`, `Aspect`) controls for single-file
/// GeoTIFF/COG DEM/DSM layers.
pub(in crate::ui) fn show_relief_controls(
    ui: &mut egui::Ui,
    layer_id: LayerId,
    relief: &ReliefSummary,
    actions: &mut Vec<LayerUiAction>,
) {
    show_relief_controls_with(ui, layer_id, relief, actions, |edit| {
        OverlayEdit::SingleRaster(SingleRasterEdit::Relief(edit))
    });
}

/// Reusable terrain relief (`Hillshade`, `Slope`, `Aspect`) controls emitting
/// [`ReliefEdit`]s wrapped through `wrap_edit` (shared by single-raster and
/// `DemMosaic` layers).
pub(in crate::ui) fn show_relief_controls_with(
    ui: &mut egui::Ui,
    layer_id: LayerId,
    relief: &ReliefSummary,
    actions: &mut Vec<LayerUiAction>,
    wrap_edit: impl Fn(ReliefEdit) -> OverlayEdit,
) {
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Relief").small());
        let mut mode = relief.mode;
        egui::ComboBox::from_id_salt(("relief_mode", layer_id))
            .selected_text(egui::RichText::new(mode.label()).small())
            .width(126.0)
            .show_ui(ui, |ui| {
                for opt in ReliefMode::ALL {
                    if ui.selectable_value(&mut mode, opt, opt.label()).clicked() {
                        actions.push(LayerUiAction::edit_raster(
                            layer_id,
                            wrap_edit(ReliefEdit::Mode(opt)),
                        ));
                    }
                }
            });
    });

    match relief.mode {
        ReliefMode::Hillshade => {
            show_relief_slider(
                ui,
                layer_id,
                ReliefSliderSpec {
                    label: "Azimuth",
                    salt: "relief_az",
                    value: relief.sun_azimuth_deg,
                    range: 0.0..=360.0,
                    logarithmic: false,
                    decimals: 0,
                    suffix: "°",
                },
                actions,
                ReliefEdit::SunAzimuth,
                &wrap_edit,
            );
            show_relief_slider(
                ui,
                layer_id,
                ReliefSliderSpec {
                    label: "Altitude",
                    salt: "relief_alt",
                    value: relief.sun_altitude_deg,
                    range: 0.0..=90.0,
                    logarithmic: false,
                    decimals: 0,
                    suffix: "°",
                },
                actions,
                ReliefEdit::SunAltitude,
                &wrap_edit,
            );
            show_relief_slider(
                ui,
                layer_id,
                ReliefSliderSpec {
                    label: "Z-factor",
                    salt: "relief_zf",
                    value: relief.z_factor,
                    range: MIN_Z_FACTOR..=MAX_Z_FACTOR,
                    logarithmic: true,
                    decimals: 2,
                    suffix: "×",
                },
                actions,
                ReliefEdit::ZFactor,
                &wrap_edit,
            );
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("Blend").small());
                let mut blend = relief.blend_mode;
                egui::ComboBox::from_id_salt(("relief_blend", layer_id))
                    .selected_text(egui::RichText::new(blend.label()).small())
                    .width(126.0)
                    .show_ui(ui, |ui| {
                        for opt in ReliefBlendMode::ALL {
                            if ui.selectable_value(&mut blend, opt, opt.label()).clicked() {
                                actions.push(LayerUiAction::edit_raster(
                                    layer_id,
                                    wrap_edit(ReliefEdit::BlendMode(opt)),
                                ));
                            }
                        }
                    });
            });
        }
        ReliefMode::Slope => {
            show_relief_slider(
                ui,
                layer_id,
                ReliefSliderSpec {
                    label: "Max slope",
                    salt: "relief_slope_max",
                    value: relief.slope_max_deg,
                    range: MIN_SLOPE_MAX_DEG..=MAX_SLOPE_MAX_DEG,
                    logarithmic: false,
                    decimals: 0,
                    suffix: "°",
                },
                actions,
                ReliefEdit::SlopeMaxDeg,
                &wrap_edit,
            );
            show_colormap_picker(
                ui,
                ("relief_colormap", layer_id),
                relief.colormap,
                relief.invert_colormap,
                |colormap, invert| {
                    actions.push(LayerUiAction::edit_raster(
                        layer_id,
                        wrap_edit(ReliefEdit::Colormap { colormap, invert }),
                    ));
                },
            );
        }
        ReliefMode::Aspect => {
            ui.weak(
                egui::RichText::new("Compass: 0° N · 90° E · 180° S · 270° W · Flat = gray")
                    .small(),
            );
        }
    }

    let vlabel = relief
        .vertical_label
        .as_deref()
        .unwrap_or("source units (unspecified vertical datum)");
    ui.weak(egui::RichText::new(format!("Vertical: {vlabel}")).small());
    if relief.gutter_fallback {
        ui.weak(egui::RichText::new("Using gutter=0 fallback (oversized chunks)").small());
    }
}

/// Commit-only decode-time NoData / black-collar override control (never fires
/// per-frame drag) shared across `SingleRaster` (Display/Scientific/Categorical)
/// and `Timeline` (Single) cards.
pub(in crate::ui) fn show_nodata_override_controls(
    ui: &mut egui::Ui,
    layer_id: LayerId,
    current: veldmap_core::tile::NodataOverride,
    source_nodata: Option<f64>,
    is_display: bool,
    actions: &mut Vec<LayerUiAction>,
    mut wrap_edit: impl FnMut(SingleRasterEdit) -> OverlayEdit,
) {
    use veldmap_core::tile::NodataOverride;

    let current = current.sanitized();
    let draft_id = ui.scope_id().with(("nodata_draft", layer_id));
    let sync_id = ui.scope_id().with(("nodata_synced", layer_id));
    let custom_open_id = ui.scope_id().with(("nodata_custom_open", layer_id));
    let seed_draft = |val: NodataOverride| -> String {
        match val {
            NodataOverride::Value(v) => format!("{v}"),
            _ => source_nodata.map_or_else(String::new, |v| format!("{v}")),
        }
    };
    let prev_key = ui.data_mut(|d| *d.get_temp_mut_or(sync_id, current.cache_key()));
    let mut custom_open = ui.data_mut(|d| {
        *d.get_temp_mut_or(custom_open_id, matches!(current, NodataOverride::Value(_)))
    });
    let mut draft = ui.data_mut(|d| {
        d.get_temp_mut_or_insert_with(draft_id, || seed_draft(current))
            .clone()
    });
    if prev_key != current.cache_key() {
        custom_open = matches!(current, NodataOverride::Value(_));
        draft = seed_draft(current);
        ui.data_mut(|d| {
            d.insert_temp(sync_id, current.cache_key());
            d.insert_temp(custom_open_id, custom_open);
            d.insert_temp(draft_id, draft.clone());
        });
    }
    let show_custom = custom_open || matches!(current, NodataOverride::Value(_));

    let mode_label = match current {
        NodataOverride::Value(v) => format!("Custom ({v})"),
        _ if custom_open => "Custom…".to_owned(),
        NodataOverride::Source => match source_nodata {
            Some(v) => format!("Source ({v})"),
            None => "Source (none)".to_owned(),
        },
        NodataOverride::Disabled => "Off".to_owned(),
    };

    ui.horizontal_wrapped(|ui| {
        ui.label(egui::RichText::new("NoData").small());
        egui::ComboBox::from_id_salt(("nodata_mode", layer_id))
            .selected_text(egui::RichText::new(mode_label).small())
            .width(108.0)
            .show_ui(ui, |ui| {
                let src_lbl = match source_nodata {
                    Some(v) => format!("Source ({v})"),
                    None => "Source (none)".to_owned(),
                };
                if ui
                    .selectable_label(
                        !show_custom && matches!(current, NodataOverride::Source),
                        src_lbl,
                    )
                    .clicked()
                {
                    custom_open = false;
                    draft = seed_draft(NodataOverride::Source);
                    ui.data_mut(|d| {
                        d.insert_temp(custom_open_id, false);
                        d.insert_temp(draft_id, draft.clone());
                    });
                    if !matches!(current, NodataOverride::Source) {
                        actions.push(LayerUiAction::edit_raster(
                            layer_id,
                            wrap_edit(SingleRasterEdit::SetNodataOverride(NodataOverride::Source)),
                        ));
                    }
                }
                if ui.selectable_label(show_custom, "Custom…").clicked() && !show_custom {
                    custom_open = true;
                    draft = seed_draft(current);
                    ui.data_mut(|d| {
                        d.insert_temp(custom_open_id, true);
                        d.insert_temp(draft_id, draft.clone());
                    });
                }
                if ui
                    .selectable_label(
                        !show_custom && matches!(current, NodataOverride::Disabled),
                        "Off (all valid)",
                    )
                    .clicked()
                {
                    custom_open = false;
                    draft = seed_draft(NodataOverride::Disabled);
                    ui.data_mut(|d| {
                        d.insert_temp(custom_open_id, false);
                        d.insert_temp(draft_id, draft.clone());
                    });
                    if !matches!(current, NodataOverride::Disabled) {
                        actions.push(LayerUiAction::edit_raster(
                            layer_id,
                            wrap_edit(SingleRasterEdit::SetNodataOverride(
                                NodataOverride::Disabled,
                            )),
                        ));
                    }
                }
            });

        if is_display
            && current != NodataOverride::Value(0.0)
            && ui
                .small_button("0 collar")
                .on_hover_text("Mask pure-black (0, 0, 0) collar pixels transparent at decode time")
                .clicked()
        {
            custom_open = true;
            draft = "0".to_owned();
            ui.data_mut(|d| {
                d.insert_temp(custom_open_id, true);
                d.insert_temp(draft_id, draft.clone());
            });
            actions.push(LayerUiAction::edit_raster(
                layer_id,
                wrap_edit(SingleRasterEdit::SetNodataOverride(NodataOverride::Value(
                    0.0,
                ))),
            ));
        }
    });

    if custom_open || matches!(current, NodataOverride::Value(_)) {
        ui.horizontal(|ui| {
            let resp = ui.add(
                egui::TextEdit::singleline(&mut draft)
                    .desired_width(72.0)
                    .hint_text("value"),
            );
            if resp.changed() {
                ui.data_mut(|d| d.insert_temp(draft_id, draft.clone()));
            }
            let parsed = draft
                .trim()
                .parse::<f64>()
                .ok()
                .and_then(NodataOverride::value);
            let commit_enter = crate::ui::widgets::submitted_with_enter(ui, &resp);
            let apply_clicked = ui
                .add_enabled(parsed.is_some(), egui::Button::new("Apply").small())
                .on_hover_text("Commit decode-time NoData override")
                .clicked();
            if (commit_enter || apply_clicked)
                && let Some(ov) = parsed
                && ov != current
            {
                actions.push(LayerUiAction::edit_raster(
                    layer_id,
                    wrap_edit(SingleRasterEdit::SetNodataOverride(ov)),
                ));
            }
        });
    }
}

/// Shared single-raster Band / Track `ComboBox` selector reused across the Raw
/// Layer Stack card and the Lenses & Sources Sidebar `▸ Raw Bands / QA / CRS`
/// section.
pub(in crate::ui) fn show_single_raster_band_selector(
    ui: &mut egui::Ui,
    id: LayerId,
    id_salt: &'static str,
    width: f32,
    single: &SingleRasterSummary,
    actions: &mut Vec<LayerUiAction>,
) {
    if single.band_options.len() <= 1 {
        return;
    }
    let is_selected = |opt: &LayerBandOption| {
        opt.track == single.active_track && opt.spec.band == single.active_spec.band
    };
    let fallback_label;
    let current_label = match single.band_options.iter().find(|opt| is_selected(opt)) {
        Some(opt) => opt.label.as_str(),
        None => {
            fallback_label = match (single.active_spec.band, single.active_track) {
                (veldmap_core::tile::BandKey::Index(i), TrackKind::Relief) => {
                    format!("Band {} · Terrain Relief (DEM)", i + 1)
                }
                _ => "Display (RGB)".to_owned(),
            };
            fallback_label.as_str()
        }
    };
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Band").small());
        egui::ComboBox::from_id_salt((id_salt, id))
            .selected_text(egui::RichText::new(current_label).small())
            .width(width)
            .show_ui(ui, |ui| {
                for opt in &single.band_options {
                    let selected = is_selected(opt);
                    if ui.selectable_label(selected, &opt.label).clicked() && !selected {
                        actions.push(LayerUiAction::SetStream(id, opt.spec));
                    }
                }
            });
    });
}
