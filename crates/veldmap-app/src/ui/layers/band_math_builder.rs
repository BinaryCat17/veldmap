//! Collapsible Layers-panel Band Math / RGB Composite builder for combining
//! bands from local multi-band GeoTIFFs, distinct loaded single-raster layers,
//! and global `DemMosaic` layers (e.g. `CHM = Local DSM - COP-DEM`), with
//! built-in [`veldmap_core::domain::ProductRecipe`] templates, custom [`BandExpr`] expressions
//! (`<= 4` inputs), and `R8Uint`/`R16Uint` [`QaMaskSchema`] selection.

use eframe::egui;
use veldmap_core::domain::{
    QaMaskSchema, RecipeKind, builtin_product_recipes_ref, builtin_qa_schemas_ref,
    default_ndvi_recipe, find_product_recipe,
};
use veldmap_core::expr::{BandExpr, DiffSign};
use veldmap_core::tile::{BandKey, PixelFormat};

use crate::band_math::BandMathMode;
use crate::layers::{
    LayerId, LayerSummary, LayerSummaryKind, LocalBandMathInput, LocalBandMathSpec,
};
use crate::ui::eo_tools::EoToolsAction;
use crate::ui::{ERROR_TEXT_COLOR, WARN_TEXT_COLOR};

use super::LayerUiAction;

/// Selectable `(LayerId, BandKey)` candidate collected from loaded
/// `SingleRaster` and `DemMosaic` layers for the Band Math builder.
#[derive(Clone, Debug, PartialEq, Eq)]
struct BandChoice {
    layer_id: LayerId,
    band: BandKey,
    label: String,
    short_label: String,
    qa_format: Option<PixelFormat>,
    is_dem_mosaic: bool,
}

impl BandChoice {
    fn key(&self) -> (LayerId, BandKey) {
        (self.layer_id, self.band)
    }

    fn supports_qa_mask(&self) -> bool {
        self.qa_format.is_some()
    }
}

/// Selected template mode inside the Band Math builder.
#[derive(Clone, Debug, PartialEq, Eq)]
enum BuilderTemplate {
    Recipe(String),
    CustomExpr,
    CustomRgb,
}

fn qa_schema_by_id(id: &str) -> QaMaskSchema {
    builtin_qa_schemas_ref()
        .iter()
        .find(|s| s.id() == id)
        .cloned()
        .unwrap_or_else(QaMaskSchema::sentinel2_scl)
}

fn qa_schema_combo_label(schema: &QaMaskSchema) -> String {
    match schema {
        QaMaskSchema::ClassIndexMask { name, .. } => format!("{name} (u8 class)"),
        QaMaskSchema::BitfieldMask { name, .. } => format!("{name} (u16 bits)"),
    }
}

pub(in crate::ui) fn has_band_math_inputs(layers: &[LayerSummary]) -> bool {
    layers.iter().any(|layer| match &layer.kind {
        LayerSummaryKind::SingleRaster(single) => !single.band_options.is_empty(),
        LayerSummaryKind::DemMosaic(_) => true,
        _ => false,
    })
}

fn collect_band_choices(layers: &[LayerSummary]) -> Vec<BandChoice> {
    let mut choices = Vec::new();
    for layer in layers {
        match &layer.kind {
            LayerSummaryKind::SingleRaster(single) => {
                let mut seen_bands = Vec::new();
                for opt in &single.band_options {
                    if seen_bands.contains(&opt.spec.band) {
                        continue;
                    }
                    seen_bands.push(opt.spec.band);
                    let qa_format = single
                        .band_options
                        .iter()
                        .find(|o| {
                            o.spec.band == opt.spec.band
                                && matches!(
                                    o.spec.format,
                                    PixelFormat::R8Uint | PixelFormat::R16Uint
                                )
                        })
                        .map(|o| o.spec.format);
                    choices.push(BandChoice {
                        layer_id: layer.id,
                        band: opt.spec.band,
                        label: format!("{} — {}", layer.name, opt.short_label),
                        short_label: opt.short_label.clone(),
                        qa_format,
                        is_dem_mosaic: false,
                    });
                }
            }
            LayerSummaryKind::DemMosaic(_) => {
                choices.push(BandChoice {
                    layer_id: layer.id,
                    band: BandKey::Index(0),
                    label: format!("{} (Global DEM)", layer.name),
                    short_label: layer.name.clone(),
                    qa_format: None,
                    is_dem_mosaic: true,
                });
            }
            _ => {}
        }
    }
    choices
}

/// Transient UI state for the Layers-panel Band Math / RGB Composite builder.
#[derive(Clone, Debug)]
pub(in crate::ui) struct BandMathBuilderState {
    pub(in crate::ui) open: bool,
    template: BuilderTemplate,
    custom_expr_text: String,
    title: String,
    slot_keys: [Option<(LayerId, BandKey)>; 4],
    qa_key: Option<(LayerId, BandKey)>,
    qa_schema_id: String,
    user_customized_slots: bool,
    user_customized_qa: bool,
}

impl Default for BandMathBuilderState {
    fn default() -> Self {
        Self {
            open: false,
            template: BuilderTemplate::Recipe("ndvi".to_owned()),
            custom_expr_text: "(b0 - b1) / (b0 + b1)".to_owned(),
            title: String::new(),
            slot_keys: [None; 4],
            qa_key: None,
            qa_schema_id: "sentinel2_scl".to_owned(),
            user_customized_slots: false,
            user_customized_qa: false,
        }
    }
}

impl BandMathBuilderState {
    pub(super) fn on_created(&mut self) {
        self.title.clear();
        self.open = false;
    }

    /// Pre-select a built-in recipe (e.g. `"chm"` from the sidebar CHM handoff)
    /// and reset slot overrides so smart defaults bind `(local DSM, COP-DEM)`.
    pub(in crate::ui) fn select_recipe(&mut self, recipe_id: &str) {
        self.template = BuilderTemplate::Recipe(recipe_id.to_owned());
        self.user_customized_slots = false;
        self.open = true;
    }

    /// Return `true` when the active builder template matches `recipe_id`.
    pub(in crate::ui) fn is_recipe(&self, recipe_id: &str) -> bool {
        matches!(&self.template, BuilderTemplate::Recipe(id) if id.eq_ignore_ascii_case(recipe_id))
    }

    fn resolved_template(
        &self,
    ) -> (
        Result<BandMathMode, String>,
        Vec<String>,
        bool,
        Option<String>,
    ) {
        match &self.template {
            BuilderTemplate::Recipe(id) => {
                let recipe = find_product_recipe(id).unwrap_or_else(default_ndvi_recipe);
                let slot_names: Vec<String> = recipe
                    .required_roles
                    .iter()
                    .enumerate()
                    .map(|(i, role)| format!("b{i} ({role})"))
                    .collect();
                match recipe.kind {
                    RecipeKind::Scalar {
                        expr,
                        diff_sign,
                        output_unit,
                        requires_vertical_metres,
                        ..
                    } => (
                        Ok(BandMathMode::scalar(expr, diff_sign)),
                        slot_names,
                        requires_vertical_metres,
                        output_unit,
                    ),
                    RecipeKind::Rgb { .. } => (
                        Ok(BandMathMode::Rgb),
                        vec!["Red".to_owned(), "Green".to_owned(), "Blue".to_owned()],
                        false,
                        None,
                    ),
                }
            }
            BuilderTemplate::CustomExpr => match BandExpr::parse(&self.custom_expr_text) {
                Ok(expr) => {
                    let req = expr.required_bands().max(1);
                    let slots = (0..req).map(|i| format!("b{i}")).collect();
                    (
                        Ok(BandMathMode::scalar(expr, DiffSign::PostMinusPre)),
                        slots,
                        false,
                        None,
                    )
                }
                Err(err) => (
                    Err(err.to_string()),
                    vec!["b0".to_owned(), "b1".to_owned()],
                    false,
                    None,
                ),
            },
            BuilderTemplate::CustomRgb => (
                Ok(BandMathMode::Rgb),
                vec!["Red".to_owned(), "Green".to_owned(), "Blue".to_owned()],
                false,
                None,
            ),
        }
    }

    fn apply_smart_defaults(&mut self, choices: &[BandChoice]) {
        if choices.is_empty() {
            self.slot_keys = [None; 4];
            self.qa_key = None;
            return;
        }
        let key_at = |idx: usize| {
            choices
                .get(idx)
                .or_else(|| choices.first())
                .map(BandChoice::key)
        };
        let is_chm = self.is_recipe("chm");
        let is_scalar = !matches!(self.template, BuilderTemplate::CustomRgb)
            && !matches!(&self.template, BuilderTemplate::Recipe(id) if find_product_recipe(id).is_some_and(|r| !r.is_scalar()));
        let is_4band_same_layer = choices.len() >= 4
            && choices[0].layer_id == choices[3].layer_id
            && choices[3].band == BandKey::Index(3);
        if is_chm {
            let local_dsm = choices
                .iter()
                .find(|c| !c.is_dem_mosaic)
                .map(BandChoice::key);
            let global_dem = choices
                .iter()
                .find(|c| c.is_dem_mosaic)
                .map(BandChoice::key);
            self.slot_keys = [
                local_dsm.or_else(|| key_at(0)),
                global_dem.or_else(|| key_at(1)),
                key_at(2),
                key_at(3),
            ];
        } else if is_4band_same_layer && is_scalar {
            self.slot_keys = [key_at(3), key_at(0), key_at(1), key_at(2)];
        } else {
            self.slot_keys = [key_at(0), key_at(1), key_at(2), key_at(3)];
        }
        if !self.user_customized_qa {
            if let Some(c) = choices.iter().find(|c| {
                c.supports_qa_mask()
                    && (c.label.to_ascii_lowercase().contains("scl")
                        || c.label.to_ascii_lowercase().contains("qa_pixel"))
            }) {
                self.qa_key = Some(c.key());
                self.qa_schema_id = if c.qa_format == Some(PixelFormat::R16Uint)
                    || c.label.to_ascii_lowercase().contains("qa_pixel")
                {
                    "landsat_qa_pixel".to_owned()
                } else {
                    "sentinel2_scl".to_owned()
                };
            } else {
                self.qa_key = None;
            }
        }
    }

    fn reconcile_choices(&mut self, choices: &[BandChoice]) {
        let missing_slot = self
            .slot_keys
            .iter()
            .any(|k| k.is_none_or(|key| !choices.iter().any(|c| c.key() == key)));
        // Re-apply smart defaults when new layers arrive (e.g. after clicking
        // "Attach COP-DEM GLO-30" in the CHM handoff) and the first two slots
        // had collapsed onto the same single raster band.
        let collapsed_duplicate_pair = choices.len() >= 2
            && self.slot_keys[0].is_some()
            && self.slot_keys[0] == self.slot_keys[1];
        if (missing_slot || collapsed_duplicate_pair) && !self.user_customized_slots {
            self.apply_smart_defaults(choices);
        } else {
            for (i, slot) in self.slot_keys.iter_mut().enumerate() {
                let valid = slot.is_some_and(|key| choices.iter().any(|c| c.key() == key));
                if !valid {
                    *slot = choices
                        .get(i)
                        .or_else(|| choices.first())
                        .map(BandChoice::key);
                }
            }
        }
        if let Some(key) = self.qa_key
            && !choices
                .iter()
                .any(|c| c.key() == key && c.supports_qa_mask())
        {
            self.qa_key = None;
        }
    }
}

fn template_label(template: &BuilderTemplate) -> String {
    match template {
        BuilderTemplate::Recipe(id) => find_product_recipe(id)
            .map(|r| r.label)
            .unwrap_or_else(|| id.clone()),
        BuilderTemplate::CustomExpr => "Custom Expression (b0..b3)".to_owned(),
        BuilderTemplate::CustomRgb => "Custom RGB Composite".to_owned(),
    }
}

fn build_local_band_math_spec(
    state: &BandMathBuilderState,
    choices: &[BandChoice],
) -> Option<LocalBandMathSpec> {
    let (mode_res, _, requires_vertical_metres, output_unit) = state.resolved_template();
    let mode = mode_res.ok()?;
    let to_input = |key: (LayerId, BandKey)| {
        let c = choices.iter().find(|c| c.key() == key)?;
        Some(LocalBandMathInput {
            layer_id: c.layer_id,
            band: c.band,
            label: c.short_label.clone(),
        })
    };
    let req = mode.required_bands();
    let inputs: Vec<LocalBandMathInput> = (0..req)
        .filter_map(|i| to_input(state.slot_keys[i]?))
        .collect();
    if inputs.len() != req {
        return None;
    }
    let qa = state.qa_key.and_then(to_input);
    let recipe_id = match &state.template {
        BuilderTemplate::Recipe(id) => Some(id.clone()),
        BuilderTemplate::CustomExpr | BuilderTemplate::CustomRgb => None,
    };
    let default_prefix = match &state.template {
        BuilderTemplate::Recipe(id) => find_product_recipe(id)
            .map(|r| r.short_label)
            .unwrap_or_else(|| id.clone()),
        BuilderTemplate::CustomExpr => "Expr".to_owned(),
        BuilderTemplate::CustomRgb => "RGB".to_owned(),
    };
    let title = if state.title.trim().is_empty() {
        format!(
            "{default_prefix} ({})",
            inputs
                .iter()
                .map(|b| b.label.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )
    } else {
        state.title.trim().to_owned()
    };
    let qa_schema = qa.as_ref().map(|_| qa_schema_by_id(&state.qa_schema_id));
    Some(LocalBandMathSpec {
        title,
        recipe_id,
        mode,
        requires_vertical_metres,
        output_unit,
        inputs,
        qa,
        qa_schema,
    })
}

/// Render the Band Math / Custom `BandExpr` / `CHM (DSM − DEM)` builder
/// embedded inside the optional dockable EO Tools window/panel (staying open
/// with actionable CTAs even before any local rasters or DEMs are loaded).
pub(in crate::ui) fn show_band_math_builder_embedded(
    ui: &mut egui::Ui,
    layers: &[LayerSummary],
    state: &mut BandMathBuilderState,
    actions: &mut Vec<LayerUiAction>,
    eo_actions: &mut Vec<EoToolsAction>,
) {
    let choices = collect_band_choices(layers);
    if choices.is_empty() {
        ui.weak(
            egui::RichText::new(
                "Load at least one local raster / DSM or attach COP-DEM GLO-30 to assign BandExpr inputs.",
            )
            .small(),
        );
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            if ui.small_button("Open Local File…").clicked() {
                actions.push(LayerUiAction::Workspace(
                    crate::ui::WorkspaceCommand::OpenFileDialog,
                ));
            }
            if ui.small_button("Attach COP-DEM GLO-30").clicked() {
                eo_actions.push(EoToolsAction::AttachCopDemGlo30);
            }
        });
        return;
    }
    show_band_math_builder_inner(ui, &choices, state, actions, false);
}

/// Render the collapsible Band Math / RGB Composite builder inside the Layers
/// panel so analysts can combine bands from local multi-band GeoTIFFs, distinct
/// loaded raster layers, or global `DemMosaic` layers.
pub(in crate::ui) fn show_band_math_builder(
    ui: &mut egui::Ui,
    layers: &[LayerSummary],
    state: &mut BandMathBuilderState,
    actions: &mut Vec<LayerUiAction>,
) {
    let choices = collect_band_choices(layers);
    if choices.is_empty() {
        state.open = false;
        return;
    }
    show_band_math_builder_inner(ui, &choices, state, actions, true);
    ui.separator();
}

fn show_band_math_builder_inner(
    ui: &mut egui::Ui,
    choices: &[BandChoice],
    state: &mut BandMathBuilderState,
    actions: &mut Vec<LayerUiAction>,
    show_close_header: bool,
) {
    state.reconcile_choices(choices);

    egui::Frame::group(ui.style()).show(ui, |ui| {
        if show_close_header {
            ui.horizontal(|ui| {
                ui.strong(egui::RichText::new("Band Math / RGB Builder").small());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("×").clicked() {
                        state.open = false;
                    }
                });
            });
        }

        let combo_w = (ui.available_width() - 62.0).max(110.0);

        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Recipe").small());
            let prev_template = state.template.clone();
            egui::ComboBox::from_id_salt("bm_builder_formula")
                .selected_text(egui::RichText::new(template_label(&state.template)).small())
                .width(combo_w)
                .show_ui(ui, |ui| {
                    for recipe in builtin_product_recipes_ref() {
                        ui.selectable_value(
                            &mut state.template,
                            BuilderTemplate::Recipe(recipe.id.clone()),
                            &recipe.label,
                        );
                    }
                    ui.separator();
                    ui.selectable_value(
                        &mut state.template,
                        BuilderTemplate::CustomExpr,
                        "Custom Expression (b0..b3)",
                    );
                    ui.selectable_value(
                        &mut state.template,
                        BuilderTemplate::CustomRgb,
                        "Custom RGB Composite",
                    );
                });
            if state.template != prev_template && !state.user_customized_slots {
                state.apply_smart_defaults(choices);
            }
        });

        if matches!(state.template, BuilderTemplate::CustomExpr) {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("Expr").small());
                ui.add(
                    egui::TextEdit::singleline(&mut state.custom_expr_text)
                        .desired_width(combo_w)
                        .font(egui::TextStyle::Monospace)
                        .hint_text("e.g. 2.5*(b0-b1)/(b0+6*b1-7.5*b2+1)"),
                );
            });
        }

        let (mode_res, slot_names, _, _) = state.resolved_template();
        if let Err(err) = &mode_res {
            ui.colored_label(ERROR_TEXT_COLOR, egui::RichText::new(err).small());
        }

        for (i, slot_name) in slot_names.iter().enumerate().take(4) {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(slot_name).small());
                let cur_label = state.slot_keys[i]
                    .and_then(|key| choices.iter().find(|c| c.key() == key))
                    .map_or("—", |c| c.label.as_str());
                let prev = state.slot_keys[i];
                egui::ComboBox::from_id_salt(("bm_builder_slot", i))
                    .selected_text(egui::RichText::new(cur_label).small())
                    .width(combo_w)
                    .show_ui(ui, |ui| {
                        for choice in choices {
                            ui.selectable_value(
                                &mut state.slot_keys[i],
                                Some(choice.key()),
                                &choice.label,
                            );
                        }
                    });
                if state.slot_keys[i] != prev {
                    state.user_customized_slots = true;
                }
            });
        }

        let qa_choices: Vec<&BandChoice> =
            choices.iter().filter(|c| c.supports_qa_mask()).collect();
        if !qa_choices.is_empty() {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("QA Mask").small());
                let cur = state
                    .qa_key
                    .and_then(|key| choices.iter().find(|c| c.key() == key))
                    .map_or("None", |c| c.label.as_str());
                let prev = state.qa_key;
                egui::ComboBox::from_id_salt("bm_builder_qa")
                    .selected_text(egui::RichText::new(cur).small())
                    .width(combo_w)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut state.qa_key, None, "None");
                        for choice in &qa_choices {
                            ui.selectable_value(
                                &mut state.qa_key,
                                Some(choice.key()),
                                &choice.label,
                            );
                        }
                    });
                if state.qa_key != prev {
                    state.user_customized_qa = true;
                    if let Some(key) = state.qa_key
                        && let Some(c) = choices.iter().find(|c| c.key() == key)
                        && c.qa_format == Some(PixelFormat::R16Uint)
                    {
                        state.qa_schema_id = "landsat_qa_pixel".to_owned();
                    }
                }
            });
            if state.qa_key.is_some() {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Schema").small());
                    let active_schema = qa_schema_by_id(&state.qa_schema_id);
                    egui::ComboBox::from_id_salt("bm_builder_qa_schema")
                        .selected_text(
                            egui::RichText::new(qa_schema_combo_label(&active_schema)).small(),
                        )
                        .width(combo_w)
                        .show_ui(ui, |ui| {
                            for schema in builtin_qa_schemas_ref() {
                                ui.selectable_value(
                                    &mut state.qa_schema_id,
                                    schema.id().to_owned(),
                                    qa_schema_combo_label(schema),
                                );
                            }
                        });
                });
            }
        }

        let duplicate_scalar_bands = mode_res.as_ref().is_ok_and(|m| {
            let req = m.required_bands();
            m.is_scalar()
                && req >= 2
                && (0..req).any(|i| {
                    state.slot_keys[i].is_some()
                        && ((i + 1)..req).any(|j| state.slot_keys[i] == state.slot_keys[j])
                })
        });
        if duplicate_scalar_bands {
            ui.colored_label(
                WARN_TEXT_COLOR,
                egui::RichText::new("Select distinct bands for all active scalar inputs.").small(),
            );
        }

        let can_create = mode_res.is_ok() && !duplicate_scalar_bands;
        ui.horizontal(|ui| {
            let title_w = (ui.available_width() - 92.0).max(96.0);
            ui.add(
                egui::TextEdit::singleline(&mut state.title)
                    .desired_width(title_w)
                    .hint_text("Layer title (optional)"),
            );
            if ui
                .add_enabled(can_create, egui::Button::new("Create Layer").small())
                .clicked()
                && let Some(spec) = build_local_band_math_spec(state, choices)
            {
                actions.push(LayerUiAction::CreateBandMath(spec));
            }
        });
    });
}
