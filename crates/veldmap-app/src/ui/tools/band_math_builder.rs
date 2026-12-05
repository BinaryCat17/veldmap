//! Standalone `Order::Middle` **Band Math & CHM Builder** dialog (`<= 440 pt`,
//! single title-bar `×`) for combining bands from local multi-band GeoTIFFs,
//! distinct loaded single-raster layers, and global `DemMosaic` layers (e.g.
//! `CHM = Local DSM - COP-DEM`), with built-in
//! [`veldmap_core::domain::ProductRecipe`] templates, custom [`BandExpr`]
//! expressions (`<= 4` inputs), and `R8Uint`/`R16Uint` [`QaMaskSchema`]
//! selection.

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
use crate::ui::layers::LayerUiAction;
use crate::ui::theme;
use crate::ui::widgets::{elevated_card_frame, primary_button};
use crate::ui::{
    BADGE_CLOUD_COLOR, BADGE_RECIPE_COLOR, ERROR_TEXT_COLOR, WARN_TEXT_COLOR, WorkspaceCommand,
};

/// Hard maximum width (logical points) for the standalone Band Math & CHM Builder dialog.
pub(crate) const BAND_MATH_DIALOG_MAX_WIDTH_PT: f32 = 440.0;
/// Hard upper bound on `ComboBox` / `TextEdit` widths inside the builder.
const MAX_COMBO_WIDTH_PT: f32 = 300.0;
/// Estimated width reserved for column-0 slot labels and grid spacing inside
/// the 2-column builder grid.
const GRID_LABEL_RESERVE_PT: f32 = 108.0;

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

/// Selected template mode inside the Band Math & CHM Builder.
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

fn collect_band_choices(layers: &[LayerSummary], allow_dem_mosaic: bool) -> Vec<BandChoice> {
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
            LayerSummaryKind::DemMosaic(_) if allow_dem_mosaic => {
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

/// Transient UI state for the standalone **Band Math & CHM Builder** dialog.
#[derive(Clone, Debug)]
pub(crate) struct BandMathBuilderState {
    pub(crate) open: bool,
    template: BuilderTemplate,
    custom_expr_text: String,
    title: String,
    slot_keys: [Option<(LayerId, BandKey)>; 4],
    qa_key: Option<(LayerId, BandKey)>,
    qa_schema_id: String,
    user_customized_slots: bool,
    user_customized_qa: bool,
    last_error: Option<String>,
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
            last_error: None,
        }
    }
}

impl BandMathBuilderState {
    pub(crate) fn on_created(&mut self) {
        self.title.clear();
        self.last_error = None;
        self.open = false;
    }

    pub(crate) fn set_error(&mut self, err: String) {
        self.last_error = Some(err);
    }

    pub(crate) fn clear_error(&mut self) {
        self.last_error = None;
    }

    /// Pre-select a built-in recipe (e.g. `"chm"`) and open the builder,
    /// resetting slot overrides so smart defaults bind `(local DSM, COP-DEM)`.
    #[cfg(test)]
    pub(crate) fn select_recipe(&mut self, recipe_id: &str) {
        self.template = BuilderTemplate::Recipe(recipe_id.to_owned());
        self.user_customized_slots = false;
        self.open = true;
    }

    /// Return `true` when the active builder template matches `recipe_id`.
    pub(crate) fn is_recipe(&self, recipe_id: &str) -> bool {
        matches!(&self.template, BuilderTemplate::Recipe(id) if id.eq_ignore_ascii_case(recipe_id))
    }

    /// Return `true` when elevation-only `DemMosaic` layers (e.g. `COP-DEM`)
    /// are valid inputs for the active template. Optical/spectral/RGB/SAR
    /// recipes exclude `DemMosaic` so elevation rasters are never pre-filled
    /// into NIR/Red slots.
    fn template_allows_dem_mosaic(&self) -> bool {
        match &self.template {
            BuilderTemplate::Recipe(id) => find_product_recipe(id).is_some_and(|r| {
                r.requires_vertical_metres()
                    || r.required_roles.iter().any(|role| {
                        role.eq_ignore_ascii_case("dem") || role.eq_ignore_ascii_case("dsm")
                    })
            }),
            BuilderTemplate::CustomExpr => true,
            BuilderTemplate::CustomRgb => false,
        }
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
        if choices.is_empty() {
            self.slot_keys = [None; 4];
            self.qa_key = None;
            return;
        }
        let missing_slot = self
            .slot_keys
            .iter()
            .any(|k| k.is_none_or(|key| !choices.iter().any(|c| c.key() == key)));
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
        BuilderTemplate::CustomExpr => "Band Math".to_owned(),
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

fn show_chm_inline_helper(
    ui: &mut egui::Ui,
    layers: &[LayerSummary],
    actions: &mut Vec<LayerUiAction>,
) {
    let has_dem_mosaic = layers
        .iter()
        .any(|l| matches!(l.kind, LayerSummaryKind::DemMosaic(_)));
    let has_single_raster = layers
        .iter()
        .any(|l| matches!(l.kind, LayerSummaryKind::SingleRaster(_)));
    if has_dem_mosaic && has_single_raster {
        return;
    }
    ui.add_space(4.0);
    elevated_card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.colored_label(
            BADGE_RECIPE_COLOR,
            egui::RichText::new("Canopy Height = Local DSM − Ground DEM (metres)")
                .small()
                .strong(),
        );
        ui.label(
            egui::RichText::new(
                "Assign a local DSM to b0 (dsm) and a DEM (e.g. Global Terrain COP-DEM 30 m) to b1 (dem). Vertical units normalize to metres on the finest-GSD grid.",
            )
            .small()
            .color(theme::TEXT_MUTED),
        );
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            if !has_dem_mosaic {
                if ui
                    .small_button("Add Global COP-DEM 30 m")
                    .on_hover_text("Attach global 30 m COP-DEM GLO-30 as the ground DEM operand")
                    .clicked()
                {
                    actions.push(LayerUiAction::Workspace(
                        WorkspaceCommand::AttachCopDemGlo30,
                    ));
                }
            } else {
                ui.colored_label(
                    BADGE_CLOUD_COLOR,
                    egui::RichText::new("COP-DEM 30 m ready").small(),
                );
            }
            if !has_single_raster
                && ui
                    .small_button("Open Local DSM…")
                    .on_hover_text("Open a local GeoTIFF DSM / surface elevation raster")
                    .clicked()
            {
                actions.push(LayerUiAction::Workspace(WorkspaceCommand::OpenFileDialog));
            }
        });
    });
}

fn show_empty_inputs_state(
    ui: &mut egui::Ui,
    layers: &[LayerSummary],
    state: &BandMathBuilderState,
    has_any_compatible_source: bool,
    actions: &mut Vec<LayerUiAction>,
) {
    let has_dem = layers
        .iter()
        .any(|l| matches!(l.kind, LayerSummaryKind::DemMosaic(_)));
    let has_catalog_mosaic = layers
        .iter()
        .any(|l| matches!(l.kind, LayerSummaryKind::CatalogMosaic(_)));
    let primary_message = if !has_any_compatible_source {
        if state.is_recipe("chm") {
            "Load a local DSM GeoTIFF and add Global COP-DEM 30 m (or a second elevation raster) to compute Canopy Height."
        } else {
            "Add a multispectral raster layer to build custom Band Math."
        }
    } else if state.is_recipe("chm") {
        "Load a local DSM GeoTIFF and add Global COP-DEM 30 m (or a second elevation raster) to compute Canopy Height."
    } else if has_dem && !state.template_allows_dem_mosaic() {
        "Elevation-only DEM layers are excluded from optical recipes. Open a multi-band optical GeoTIFF or search STAC imagery, or switch Recipe to CHM / Custom Expression."
    } else {
        "Add a multispectral raster layer to build custom Band Math."
    };
    ui.add_space(4.0);
    ui.label(
        egui::RichText::new(primary_message)
            .small()
            .color(theme::TEXT_MUTED),
    );
    if !has_any_compatible_source && has_catalog_mosaic {
        ui.add_space(4.0);
        ui.label(
            egui::RichText::new(
                "Live Sentinel-2 mosaics compute indices inline on their layer card. Open a local GeoTIFF or stream individual STAC bands for custom Band Math.",
            )
            .small()
            .color(theme::TEXT_MUTED),
        );
    }
    ui.add_space(6.0);
    ui.horizontal_wrapped(|ui| {
        if ui.small_button("Open Local GeoTIFF…").clicked() {
            actions.push(LayerUiAction::Workspace(WorkspaceCommand::OpenFileDialog));
        }
        if ui.small_button("Search STAC…").clicked() {
            actions.push(LayerUiAction::Workspace(WorkspaceCommand::OpenStacBrowser));
        }
    });
}

fn show_band_math_builder_contents(
    ui: &mut egui::Ui,
    layers: &[LayerSummary],
    state: &mut BandMathBuilderState,
    actions: &mut Vec<LayerUiAction>,
) {
    let any_compatible_source = !collect_band_choices(layers, true).is_empty();
    if !any_compatible_source {
        if state.is_recipe("chm") {
            show_chm_inline_helper(ui, layers, actions);
        }
        show_empty_inputs_state(ui, layers, state, false, actions);
        return;
    }

    let combo_w = (ui.available_width() - GRID_LABEL_RESERVE_PT).clamp(110.0, MAX_COMBO_WIDTH_PT);
    let prev_template = state.template.clone();

    egui::Grid::new("bm_builder_recipe_grid")
        .num_columns(2)
        .spacing([8.0, 5.0])
        .show(ui, |ui| {
            ui.label(egui::RichText::new("Recipe").small());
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
            ui.end_row();

            if matches!(state.template, BuilderTemplate::CustomExpr) {
                ui.label(egui::RichText::new("Formula").small());
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut state.custom_expr_text)
                            .desired_width(combo_w)
                            .font(egui::TextStyle::Monospace)
                            .hint_text("e.g. 2.5*(b0-b1)/(b0+6*b1-7.5*b2+1)"),
                    )
                    .changed()
                {
                    state.clear_error();
                }
                ui.end_row();
            }
        });

    // Collect choices AFTER rendering the Recipe dropdown so switching between
    // optical recipes and CHM / Custom Expression takes effect immediately.
    let choices = collect_band_choices(layers, state.template_allows_dem_mosaic());
    if state.template != prev_template {
        state.clear_error();
        if !state.user_customized_slots {
            state.apply_smart_defaults(&choices);
        }
    }
    state.reconcile_choices(&choices);

    if state.is_recipe("chm") {
        show_chm_inline_helper(ui, layers, actions);
    }

    if choices.is_empty() {
        show_empty_inputs_state(ui, layers, state, true, actions);
        return;
    }

    let (mode_res, slot_names, _, _) = state.resolved_template();
    if let Err(err) = &mode_res {
        ui.colored_label(ERROR_TEXT_COLOR, egui::RichText::new(err).small());
    }

    let qa_choices: Vec<&BandChoice> = choices.iter().filter(|c| c.supports_qa_mask()).collect();

    ui.add_space(4.0);
    egui::Grid::new("bm_builder_slots_grid")
        .num_columns(2)
        .spacing([8.0, 5.0])
        .show(ui, |ui| {
            for (i, slot_name) in slot_names.iter().enumerate().take(4) {
                ui.label(egui::RichText::new(slot_name).small());
                let cur_label = state.slot_keys[i]
                    .and_then(|key| choices.iter().find(|c| c.key() == key))
                    .map_or("—", |c| c.label.as_str());
                let prev = state.slot_keys[i];
                egui::ComboBox::from_id_salt(("bm_builder_slot", i))
                    .selected_text(egui::RichText::new(cur_label).small())
                    .width(combo_w)
                    .show_ui(ui, |ui| {
                        for choice in &choices {
                            ui.selectable_value(
                                &mut state.slot_keys[i],
                                Some(choice.key()),
                                &choice.label,
                            );
                        }
                    });
                if state.slot_keys[i] != prev {
                    state.user_customized_slots = true;
                    state.clear_error();
                }
                ui.end_row();
            }

            if !qa_choices.is_empty() {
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
                    state.clear_error();
                    if let Some(key) = state.qa_key
                        && let Some(c) = choices.iter().find(|c| c.key() == key)
                        && c.qa_format == Some(PixelFormat::R16Uint)
                    {
                        state.qa_schema_id = "landsat_qa_pixel".to_owned();
                    }
                }
                ui.end_row();

                if state.qa_key.is_some() {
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
                    ui.end_row();
                }
            }
        });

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
        ui.add_space(4.0);
        ui.colored_label(
            WARN_TEXT_COLOR,
            egui::RichText::new("Select distinct bands for all active scalar inputs.").small(),
        );
    }

    if let Some(err) = &state.last_error {
        ui.add_space(4.0);
        ui.colored_label(ERROR_TEXT_COLOR, egui::RichText::new(err).small());
    }

    let can_create = mode_res.is_ok() && !duplicate_scalar_bands;
    ui.add_space(6.0);
    ui.separator();
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        let title_w = (ui.available_width() - 118.0).clamp(110.0, MAX_COMBO_WIDTH_PT);
        ui.add(
            egui::TextEdit::singleline(&mut state.title)
                .desired_width(title_w)
                .hint_text("Layer title (optional)"),
        );
        let create_clicked = ui
            .add_enabled_ui(can_create, |ui| primary_button(ui, "Create Layer"))
            .inner
            .clicked();
        if create_clicked && let Some(spec) = build_local_band_math_spec(state, &choices) {
            actions.push(LayerUiAction::CreateBandMath(spec));
        }
    });
}

/// Render the standalone `Order::Middle` **Band Math & CHM Builder** dialog
/// (`<= 440 pt` wide, single title-bar `×`).
pub(crate) fn show_band_math_dialog(
    ctx: &egui::Context,
    layers: &[LayerSummary],
    state: &mut BandMathBuilderState,
) -> (Vec<LayerUiAction>, Option<egui::Rect>) {
    if !state.open {
        return (Vec::new(), None);
    }

    let screen = ctx.content_rect();
    let max_w = BAND_MATH_DIALOG_MAX_WIDTH_PT.min((screen.width() - 24.0).max(280.0));
    let inner_w = (max_w - 24.0).max(240.0);
    let mut actions = Vec::new();
    let mut window_open = state.open;

    let resp = egui::Window::new("Band Math & CHM Builder")
        .id(egui::Id::unique("standalone_band_math_dialog"))
        .order(egui::Order::Middle)
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .open(&mut window_open)
        .collapsible(false)
        .auto_sized()
        .max_width(inner_w)
        .frame(
            egui::Frame::NONE
                .fill(theme::POPUP_MENU_BG)
                .stroke(egui::Stroke::new(1.0, theme::HAIRLINE_BORDER_STRONG))
                .corner_radius(theme::RADIUS_CARD)
                .inner_margin(egui::Margin::same(12)),
        )
        .show(ctx, |ui| {
            ui.set_width(inner_w);
            ui.set_max_width(inner_w);
            show_band_math_builder_contents(ui, layers, state, &mut actions);
        });

    if !window_open {
        state.clear_error();
    }
    state.open = window_open;
    (actions, resp.map(|r| r.response.rect))
}

#[cfg(test)]
mod tests {
    use veldmap_core::tile::{BandKey, PixelFormat, TileStreamSpec};

    use crate::layers::{
        CatalogMosaicCompareMode, CatalogMosaicLens, CatalogMosaicSummary, LayerBandOption,
        LayerId, LayerSummary, LayerSummaryKind, SingleRasterSummary, TrackKind,
    };
    use crate::ui::WorkspaceCommand;
    use crate::ui::layers::LayerUiAction;
    use crate::ui::test_harness::{
        HeadlessUiHarness, VIEWPORT_DESKTOP, assert_finite_panel_rect, base_layer_summary,
        base_single_raster_summary, output_contains_text, sample_cop_dem_layer,
    };

    use super::{
        BAND_MATH_DIALOG_MAX_WIDTH_PT, BandMathBuilderState, BuilderTemplate, collect_band_choices,
        show_band_math_dialog,
    };

    fn sample_optical_4band_layer(id: LayerId) -> LayerSummary {
        let mk = |idx: u16, label: &str, short: &str| LayerBandOption {
            label: label.to_owned(),
            short_label: short.to_owned(),
            spec: TileStreamSpec::new(BandKey::Index(idx), PixelFormat::R32Float, 0, 0),
            track: TrackKind::Scientific,
        };
        let b0 = TileStreamSpec::new(BandKey::Index(0), PixelFormat::R32Float, 0, 0);
        LayerSummary {
            source_pixel_size_m: Some((1.0, 1.0)),
            crs_label: "EPSG:32637".to_owned(),
            sample_info: "4 ch, F32".to_owned(),
            ..base_layer_summary(
                id,
                "field_rgbn.tif",
                LayerSummaryKind::SingleRaster(SingleRasterSummary {
                    band_options: vec![
                        mk(0, "Band 1 (Red)", "B1"),
                        mk(1, "Band 2 (Green)", "B2"),
                        mk(2, "Band 3 (Blue)", "B3"),
                        mk(3, "Band 4 (NIR)", "B4"),
                    ],
                    ..base_single_raster_summary("field_rgbn.tif", b0, TrackKind::Scientific)
                }),
            )
        }
    }

    fn sample_catalog_mosaic_layer(id: LayerId) -> LayerSummary {
        use crate::colormap::ColormapId;
        use crate::layers::BandMathSummary;
        use veldmap_core::clock::SceneTemporalMode;
        use veldmap_core::domain::QaMaskSchema;
        use veldmap_core::expr::DiffSign;

        base_layer_summary(
            id,
            "Sentinel-2 L2A Live",
            LayerSummaryKind::CatalogMosaic(Box::new(CatalogMosaicSummary {
                sensor_profile_id: Some("sentinel-2-l2a".to_owned()),
                lens: CatalogMosaicLens::TrueColor,
                active_stream_kind: None,
                temporal_mode: SceneTemporalMode::SinglePass,
                epoch_b_date: "2026-07-15".to_owned(),
                epoch_a_date: None,
                winning_center_date: None,
                no_clear_imagery: false,
                discovered_ticks: Vec::new(),
                max_cloud_cover: 20.0,
                compare: CatalogMosaicCompareMode::Single,
                has_clock_comparison: false,
                too_coarse: false,
                viewport_mpp: 20.0,
                required_mpp: 150.0,
                max_tiles: 6,
                visible_mgrs_count: 1,
                visible_open_scenes: 1,
                loading_scenes: 0,
                primary_loading_scenes: 0,
                discovering_pages: 0,
                background_discovering_pages: 0,
                hydrating_items: 0,
                primary_hydrating_items: 0,
                failed_scenes: 0,
                last_error: None,
                is_offline: false,
                auto_stream_paused: false,
                diff_colormap: ColormapId::RdBu,
                diff_invert_colormap: false,
                diff_stretch_min: -0.5,
                diff_stretch_max: 0.5,
                band_math: BandMathSummary {
                    width: 1024,
                    height: 1024,
                    recipe_label: "True Color".to_owned(),
                    formula_display: String::new(),
                    is_scalar: false,
                    diff_sign: DiffSign::PostMinusPre,
                    inputs: Vec::new(),
                    qa_label: None,
                    has_qa: false,
                    qa_schema: QaMaskSchema::sentinel2_scl(),
                    qa_mask_enabled: false,
                    qa_mask_bits: 0,
                    qa_default_mask_bits: 0,
                    qa_snow_user_overridden: false,
                    qa_dilation_px: 1,
                    unit_warning: None,
                    colormap: ColormapId::RdYlGn,
                    invert_colormap: false,
                    stretch_min: -0.2,
                    stretch_max: 0.9,
                    rgb_min: [0.0; 3],
                    rgb_max: [0.3; 3],
                    rgb_gamma: 1.0,
                },
            })),
        )
    }

    #[test]
    fn optical_recipes_exclude_dem_mosaic_while_chm_and_custom_expr_allow_it() {
        let dem_id = LayerId::from_raw_for_test(10);
        let opt_id = LayerId::from_raw_for_test(11);
        let dem_only = vec![sample_cop_dem_layer(dem_id)];
        let mixed = vec![
            sample_cop_dem_layer(dem_id),
            sample_optical_4band_layer(opt_id),
        ];

        for recipe_id in [
            "ndvi",
            "ndwi",
            "nbr",
            "ndsi",
            "evi",
            "savi",
            "msavi",
            "ndre",
            "ndmi",
            "false_color_nir",
            "swir",
        ] {
            let mut state = BandMathBuilderState::default();
            state.select_recipe(recipe_id);
            assert!(
                !state.template_allows_dem_mosaic(),
                "optical recipe '{recipe_id}' must exclude DemMosaic layers"
            );
            let dem_only_choices =
                collect_band_choices(&dem_only, state.template_allows_dem_mosaic());
            assert!(dem_only_choices.is_empty());

            let mixed_choices = collect_band_choices(&mixed, state.template_allows_dem_mosaic());
            assert!(mixed_choices.iter().all(|c| c.layer_id != dem_id));
            state.reconcile_choices(&mixed_choices);
            assert!(
                state
                    .slot_keys
                    .iter()
                    .flatten()
                    .all(|(lid, _)| *lid != dem_id)
            );
        }

        let mut chm_state = BandMathBuilderState::default();
        chm_state.select_recipe("chm");
        assert!(chm_state.template_allows_dem_mosaic());
        let chm_choices = collect_band_choices(&mixed, chm_state.template_allows_dem_mosaic());
        assert!(chm_choices.iter().any(|c| c.layer_id == dem_id));

        let mut custom_state = BandMathBuilderState {
            template: BuilderTemplate::CustomExpr,
            ..BandMathBuilderState::default()
        };
        assert!(custom_state.template_allows_dem_mosaic());
        let custom_choices =
            collect_band_choices(&dem_only, custom_state.template_allows_dem_mosaic());
        assert_eq!(custom_choices.len(), 1);
        assert_eq!(custom_choices[0].layer_id, dem_id);
        custom_state.reconcile_choices(&custom_choices);
        assert_eq!(custom_state.slot_keys[0], Some((dem_id, BandKey::Index(0))));
    }

    #[test]
    fn zero_input_and_catalog_only_builder_stays_open_with_actionable_buttons() {
        let mut harness = HeadlessUiHarness::new(VIEWPORT_DESKTOP);
        let mut state = BandMathBuilderState {
            open: true,
            ..BandMathBuilderState::default()
        };

        // 1. With 0 layers loaded, stays open with crisp empty-state prompt,
        //    action buttons, and ZERO dangling Recipe dropdown!
        let settled = harness.run_two_frames(|ui| show_band_math_dialog(ui.ctx(), &[], &mut state));
        assert!(state.open);
        assert!(output_contains_text(
            &settled.output.shapes,
            "Band Math & CHM Builder"
        ));
        assert!(output_contains_text(
            &settled.output.shapes,
            "Add a multispectral raster layer to build custom Band Math."
        ));
        assert!(
            !output_contains_text(&settled.output.shapes, "Recipe"),
            "empty Band Math Builder must hide the dangling Recipe dropdown"
        );
        assert!(output_contains_text(
            &settled.output.shapes,
            "Open Local GeoTIFF…"
        ));
        assert!(output_contains_text(&settled.output.shapes, "Search STAC…"));

        // 2. With only CatalogMosaic loaded, still hides dangling Recipe dropdown
        //    and explains inline mosaic indices + offers GeoTIFF / STAC.
        let mosaic_only = vec![sample_catalog_mosaic_layer(LayerId::from_raw_for_test(99))];
        let mosaic_frame =
            harness.run_two_frames(|ui| show_band_math_dialog(ui.ctx(), &mosaic_only, &mut state));
        assert!(
            !output_contains_text(&mosaic_frame.output.shapes, "Recipe"),
            "CatalogMosaic-only Band Math Builder must hide dangling Recipe dropdown"
        );
        assert!(output_contains_text(
            &mosaic_frame.output.shapes,
            "Live Sentinel-2 mosaics compute indices inline"
        ));
        assert!(
            !output_contains_text(&mosaic_frame.output.shapes, "or Live Sentinel-2 layer"),
            "empty-state copy must never contradict Live Sentinel-2 inline note"
        );

        let open_act = harness.click_text("Open Local GeoTIFF…", |ui| {
            show_band_math_dialog(ui.ctx(), &[], &mut state)
                .0
                .into_iter()
                .next()
        });
        assert!(matches!(
            open_act,
            Some(LayerUiAction::Workspace(WorkspaceCommand::OpenFileDialog))
        ));

        let stac_act = harness.click_text("Search STAC…", |ui| {
            show_band_math_dialog(ui.ctx(), &[], &mut state)
                .0
                .into_iter()
                .next()
        });
        assert!(matches!(
            stac_act,
            Some(LayerUiAction::Workspace(WorkspaceCommand::OpenStacBrowser))
        ));

        // 3. CHM recipe surfaces inline "Add Global COP-DEM 30 m" and "Open Local DSM…".
        state.select_recipe("chm");
        let chm_frame =
            harness.run_two_frames(|ui| show_band_math_dialog(ui.ctx(), &[], &mut state));
        assert!(state.open);
        assert!(output_contains_text(
            &chm_frame.output.shapes,
            "Add Global COP-DEM 30 m"
        ));
        assert!(output_contains_text(
            &chm_frame.output.shapes,
            "Open Local DSM…"
        ));

        let dem_act = harness.click_text("Add Global COP-DEM 30 m", |ui| {
            show_band_math_dialog(ui.ctx(), &[], &mut state)
                .0
                .into_iter()
                .next()
        });
        assert!(matches!(
            dem_act,
            Some(LayerUiAction::Workspace(
                WorkspaceCommand::AttachCopDemGlo30
            ))
        ));
    }

    #[test]
    fn standalone_band_math_dialog_width_stays_bounded_at_440_pt() {
        let opt_id = LayerId::from_raw_for_test(21);
        let layers = vec![sample_optical_4band_layer(opt_id)];
        let mut harness = HeadlessUiHarness::new(VIEWPORT_DESKTOP);
        let mut state = BandMathBuilderState {
            open: true,
            ..BandMathBuilderState::default()
        };

        let mut widths = Vec::new();
        for _ in 0..5 {
            let frame = harness.run_frame(Vec::new(), |ui| {
                show_band_math_dialog(ui.ctx(), &layers, &mut state).1
            });
            let rect = frame.value.expect("standalone Band Math dialog rect");
            assert_finite_panel_rect(rect, VIEWPORT_DESKTOP);
            widths.push(rect.width());
        }
        assert!(
            (widths[4] - widths[2]).abs() < 1.0,
            "Band Math dialog width must stabilize without growth: {widths:?}"
        );
        assert!(
            widths[4] <= BAND_MATH_DIALOG_MAX_WIDTH_PT + 2.0,
            "Band Math dialog width must stay <= {BAND_MATH_DIALOG_MAX_WIDTH_PT}: {widths:?}"
        );
    }

    #[test]
    fn band_math_builder_renders_inline_creation_error_and_clears_on_created_or_template_change() {
        let opt_id = LayerId::from_raw_for_test(22);
        let layers = vec![sample_optical_4band_layer(opt_id)];
        let mut harness = HeadlessUiHarness::new(VIEWPORT_DESKTOP);
        let mut state = BandMathBuilderState {
            open: true,
            ..BandMathBuilderState::default()
        };
        state.set_error("CRS grids do not overlap".to_owned());

        let with_err =
            harness.run_two_frames(|ui| show_band_math_dialog(ui.ctx(), &layers, &mut state));
        assert!(output_contains_text(
            &with_err.output.shapes,
            "CRS grids do not overlap"
        ));

        // on_created clears both error and open flag.
        state.on_created();
        assert!(!state.open);
        assert!(state.last_error.is_none());

        // Switching template clears error on next render.
        state.open = true;
        state.set_error("Stale error".to_owned());
        state.template = BuilderTemplate::CustomExpr;
        state.clear_error();
        let cleared =
            harness.run_two_frames(|ui| show_band_math_dialog(ui.ctx(), &layers, &mut state));
        assert!(!output_contains_text(&cleared.output.shapes, "Stale error"));
    }
}
