//! Frame UI layout, floating windows, collapsible workbench, globe viewport
//! painting, HUD overlays, fault banners, and global keyboard/drag-drop input
//! for [`VeldmapApp`].

use std::path::PathBuf;

use eframe::egui;
use eframe::egui_wgpu;

use crate::format;
use crate::ui;
use crate::ui::context_drawer::{ContextDrawerInputs, ContextDrawerTab, show_context_drawer};
use crate::ui::crs_picker::show_crs_picker_window;
use crate::ui::eo_tools::quick_help::show_quick_help_window;
use crate::ui::eo_tools::{
    EoToolKind, EoToolPlacement, EoToolsInputs, show_eo_tools_docked, show_eo_tools_floating,
};
use crate::ui::export_geotiff::{ExportGeoTiffInputs, show_export_geotiff_modal};
use crate::ui::export_png::{ExportPngUiAction, ExportPngWindowInputs, show_export_png_window};
use crate::ui::hud;
use crate::ui::measure::show_measure_window;
use crate::ui::omnibar::OmnibarInputs;
use crate::ui::resolution_hud::{ResolutionHudInputs, show_resolution_metered_hud};
use crate::ui::settings::show_settings_window;
use crate::ui::sidebar::{SidebarInputs, show_sidebar_panel};
use crate::ui::timeline_ribbon::{
    TimelineRibbonInputs, project_timeline_ribbon_context, show_timeline_ribbon,
};
use crate::ui::toolbar::{self, ToolbarInputs};
use crate::ui::vector_editor::{show_unsaved_changes_modal, show_vector_editor_window};
use crate::vectors::VectorEditTool;

use super::VeldmapApp;
use super::png_export;
use super::viewport_bridge::{self, GlobePaintCallback, clamped_ppp, viewport_pixels};
use super::viewport_input::{ViewportInputCtx, ViewportToolMode};

/// Strict top-of-stack z-order dismissal targets handled by global `Escape`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EscapeDismissTarget {
    CloseGuard,
    CrsPicker,
    ExportPng,
    ExportGeoTiff,
    Settings,
    QuickHelp,
    FloatingEoTools,
    OmnibarPopup,
    ViewportTool,
    ClickInspect,
}

/// Read-only snapshot of dismissible UI layers ordered from highest to lowest
/// z-order priority for global `Escape` handling.
#[derive(Clone, Copy, Debug, Default)]
struct EscapeStackSnapshot {
    close_guard_open: bool,
    crs_picker_open: bool,
    export_png_open: bool,
    export_geotiff_open: bool,
    settings_open: bool,
    quick_help_open: bool,
    floating_eo_tools_open: bool,
    omnibar_popup_open: bool,
    viewport_tool_active: bool,
    click_inspect_open: bool,
}

/// Resolve the single topmost dismissible target in strict z-order:
/// 1. `close_guard`
/// 2. Open modal dialogs (`crs_picker`, `export_png`, `export_geotiff`, `settings`, `quick_help`)
/// 3. Floating `eo_tools` (only when open and floating)
/// 4. `omnibar.popup_open`
/// 5. Active exclusive viewport tool (`Measure` / `Edit` / `Swipe` / `DrawAoiBox`)
/// 6. `click_inspect_state`
const fn resolve_escape_target(stack: EscapeStackSnapshot) -> Option<EscapeDismissTarget> {
    if stack.close_guard_open {
        Some(EscapeDismissTarget::CloseGuard)
    } else if stack.crs_picker_open {
        Some(EscapeDismissTarget::CrsPicker)
    } else if stack.export_png_open {
        Some(EscapeDismissTarget::ExportPng)
    } else if stack.export_geotiff_open {
        Some(EscapeDismissTarget::ExportGeoTiff)
    } else if stack.settings_open {
        Some(EscapeDismissTarget::Settings)
    } else if stack.quick_help_open {
        Some(EscapeDismissTarget::QuickHelp)
    } else if stack.floating_eo_tools_open {
        Some(EscapeDismissTarget::FloatingEoTools)
    } else if stack.omnibar_popup_open {
        Some(EscapeDismissTarget::OmnibarPopup)
    } else if stack.viewport_tool_active {
        Some(EscapeDismissTarget::ViewportTool)
    } else if stack.click_inspect_open {
        Some(EscapeDismissTarget::ClickInspect)
    } else {
        None
    }
}

/// Check and consume unmodified `Key::Escape` for the topmost dismissible layer,
/// yielding first to any open `egui` popup (`ComboBox` / `menu_button` / context
/// menu). Runs above `!ctx.egui_wants_keyboard_input()` so Escape works even
/// while a `TextEdit` holds focus.
fn take_global_escape_target(
    ctx: &egui::Context,
    stack: EscapeStackSnapshot,
) -> Option<EscapeDismissTarget> {
    if egui::Popup::is_any_open(ctx) {
        return None;
    }
    let target = resolve_escape_target(stack)?;
    let consumed = ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
    if !consumed {
        return None;
    }
    if target == EscapeDismissTarget::OmnibarPopup {
        let focused = ctx.memory(|m| m.focused());
        if let Some(id) = focused {
            ctx.memory_mut(|m| m.surrender_focus(id));
        }
    }
    Some(target)
}

/// Dismiss the Export GeoTIFF modal on `Escape` only when no background export
/// is currently in flight (`!export_in_flight`), matching the modal's own close
/// lock while still consuming `Escape` at this z-order so lower layers stay put.
fn dismiss_export_geotiff_on_escape(open: &mut bool, export_in_flight: bool) -> bool {
    if !export_in_flight {
        *open = false;
        true
    } else {
        false
    }
}

/// Reconcile `swipe` against the current raster overlay stack, clearing
/// `scene_clock.comparison()` whenever removing an `IntraLayerEpochs` target
/// exits Swipe and no remaining temporal layer holds a comparison mode.
fn reconcile_active_swipe_and_comparison(
    scene: &mut crate::scene::SceneState,
    swipe: &mut super::swipe::SwipeState,
) -> (Vec<crate::layers::LayerListEntry>, bool) {
    let entries = scene.overlays().layer_list_entries();
    let was_intra = swipe.intra_layer_id().is_some();
    let changed = swipe.reconcile_layers(&entries);
    if changed && was_intra && !swipe.is_active() {
        let summaries = scene.overlays().layer_summaries_arc();
        let any_other_layer_comparing = summaries.iter().any(|s| match &s.kind {
            crate::layers::LayerSummaryKind::CatalogMosaic(cm) => {
                !matches!(cm.compare, crate::layers::CatalogMosaicCompareMode::Single)
            }
            crate::layers::LayerSummaryKind::Timeline(tl) => {
                !matches!(tl.compare, crate::layers::TimelineCompareMode::Single)
            }
            _ => false,
        });
        if !any_other_layer_comparing {
            let _ = scene.clear_scene_clock_comparison();
        }
    }
    (entries, changed)
}

impl VeldmapApp {
    fn escape_stack_snapshot(&self) -> EscapeStackSnapshot {
        EscapeStackSnapshot {
            close_guard_open: self.close_guard.pending().is_some(),
            crs_picker_open: self.panels.crs_picker.is_open(),
            export_png_open: self.png_export.is_modal_open(),
            export_geotiff_open: self.panels.export_geotiff.open,
            settings_open: self.panels.settings.is_open(),
            quick_help_open: self.panels.quick_help_open,
            floating_eo_tools_open: self.panels.eo_tools.is_open()
                && self.panels.eo_tools.placement == EoToolPlacement::Floating,
            omnibar_popup_open: self.panels.toolbar.omnibar.popup_open,
            viewport_tool_active: self.active_viewport_tool() != ViewportToolMode::Navigate,
            click_inspect_open: self.scene.click_inspect_state().is_some(),
        }
    }

    fn handle_global_escape(&mut self, ctx: &egui::Context) -> bool {
        let Some(target) = take_global_escape_target(ctx, self.escape_stack_snapshot()) else {
            return false;
        };
        match target {
            EscapeDismissTarget::CloseGuard => {
                self.close_guard.cancel();
            }
            EscapeDismissTarget::CrsPicker => {
                self.panels.crs_picker.close();
            }
            EscapeDismissTarget::ExportPng => {
                self.png_export.close_modal();
            }
            EscapeDismissTarget::ExportGeoTiff => {
                let in_flight = self.scene.geotiff_export().progress().is_some();
                if dismiss_export_geotiff_on_escape(&mut self.panels.export_geotiff.open, in_flight)
                {
                    self.geotiff_preview_cache = None;
                }
            }
            EscapeDismissTarget::Settings => {
                self.panels.settings.close();
            }
            EscapeDismissTarget::QuickHelp => {
                self.panels.quick_help_open = false;
            }
            EscapeDismissTarget::FloatingEoTools => {
                self.close_eo_tools();
            }
            EscapeDismissTarget::OmnibarPopup => {
                self.panels.toolbar.omnibar.close_popup();
            }
            EscapeDismissTarget::ViewportTool => {
                if self.scene.vector_edit().is_active()
                    && self.scene.vector_edit().is_dragging_vertex()
                {
                    self.viewport.cancel_edit_drag();
                    self.scene
                        .mutate_vector_edit(|ed, vecs| ed.cancel_vertex_drag(vecs));
                } else if self.scene.vector_edit().is_active()
                    && self.scene.vector_editor_summary().draft_vertex_count > 0
                {
                    self.scene
                        .mutate_vector_edit(|ed, vecs| ed.cancel_draft(vecs));
                } else {
                    self.set_viewport_tool(ViewportToolMode::Navigate, None);
                }
            }
            EscapeDismissTarget::ClickInspect => {
                self.scene.clear_click_inspect();
            }
        }
        true
    }

    pub(super) fn show_toolbar(&mut self, ui: &mut egui::Ui, frame: &eframe::Frame) -> bool {
        let query = self.panels.toolbar.omnibar.query().to_owned();
        let _ = self.omnibar.update_local(
            &query,
            self.storage.sites(),
            &self.storage.session().bookmarks,
            self.scene.vectors(),
        );
        let online_results = self.scene.geocoder().results_for_query(&query);
        let omnibar_suggestions = self.omnibar.merged_suggestions(online_results);
        let online_status = self.scene.geocoder().status_for_query(&query);
        let geocoder_attribution = self.scene.geocoder().attribution_for_query(&query);

        let active_basemap = self.effective_basemap();
        let settings = self.storage.settings();
        let basemap_status = self.scene.basemap().status_snapshot();
        let toolbar_actions = toolbar::show_top_toolbar(
            ui,
            ToolbarInputs {
                active_basemap,
                custom_xyz_configured: settings
                    .xyz
                    .active_profile()
                    .is_some_and(crate::storage::settings::XyzProfile::is_configured),
                show_graticule: settings.show_graticule,
                basemap_status: &basemap_status,
                adapter_label: &self.adapter_label,
                layer_count: self.scene.total_layer_count(),
                raster_layer_count: self.scene.overlays().layer_count(),
                unavailable_layer_count: self.restore_tracker.unavailable_count(),
                sidebar_open: self.panels.sidebar_open,
                active_eo_tool: self.panels.eo_tools.active_tool,
                help_open: self.panels.quick_help_open,
                measure_active: self.scene.measure().is_active(),
                edit_active: self.scene.vector_edit().is_active(),
                has_unsaved_edits: self.scene.vectors().has_dirty_layers(),
                swipe_active: self.swipe.is_active(),
                analytics_open: self.panels.context_drawer.open,
                recent_files: &self.storage.session().recent_files,
                bookmarks: &self.storage.session().bookmarks,
                omnibar: OmnibarInputs {
                    suggestions: &omnibar_suggestions,
                    gazetteer_count: if self.panels.toolbar.omnibar.popup_open
                        || !self.panels.toolbar.omnibar.query.trim().is_empty()
                    {
                        self.omnibar.gazetteer_count()
                    } else {
                        0
                    },
                    online_enabled: settings.geocoder.enabled,
                    offline_mode: self.scene.is_offline(),
                    online_status: &online_status,
                    geocoder_attribution,
                },
            },
            &mut self.panels.toolbar,
        );
        self.apply_toolbar_actions(toolbar_actions, frame)
    }

    fn show_settings_if_open(&mut self, ctx: &egui::Context) -> bool {
        if !self.panels.settings.is_open() {
            return false;
        }
        self.storage.maybe_refresh_disk_stats(false);
        let disk_status = self.storage.disk_cache_status();
        let settings_actions = show_settings_window(
            ctx,
            self.storage.settings(),
            &disk_status,
            self.scene.is_offline_locked(),
            &mut self.panels.settings,
        );
        let mut needs_repaint = false;
        for action in settings_actions {
            needs_repaint |= self.apply_settings_action(ctx, action);
        }
        needs_repaint
    }

    pub(super) fn show_floating_windows(
        &mut self,
        ctx: &egui::Context,
        frame: &eframe::Frame,
    ) -> bool {
        let mut needs_repaint = self.show_settings_if_open(ctx);
        if self.panels.quick_help_open {
            let prev_open = self.panels.quick_help_open;
            let _ =
                show_quick_help_window(ctx, &self.adapter_label, &mut self.panels.quick_help_open);
            if self.panels.quick_help_open != prev_open {
                needs_repaint = true;
            }
        }
        needs_repaint |= self.show_eo_tools_floating_if_open(ctx, frame);
        if let Some(crs_action) = show_crs_picker_window(ctx, &mut self.panels.crs_picker) {
            needs_repaint |= self.apply_crs_picker_action(crs_action);
        }
        let measure_summary = self.scene.measure().summary();
        if let Some(measure_action) =
            show_measure_window(ctx, measure_summary, &self.panels.measure)
        {
            needs_repaint |= self.apply_measure_action(measure_action, frame);
        }
        if self.scene.vector_edit().is_active() {
            let editor_summary = self.scene.vector_editor_summary();
            let vector_summaries = self.scene.vectors().summaries();
            let (editor_actions, _rect) = show_vector_editor_window(
                ctx,
                &editor_summary,
                &vector_summaries,
                &mut self.panels.vector_editor,
            );
            if !editor_actions.is_empty() {
                needs_repaint |= self.apply_vector_editor_actions(ctx, editor_actions, frame);
            }
        }
        if let Some(pending) = self.close_guard.pending() {
            let dirty_names: Vec<String> = match pending.target_vector_id() {
                Some(id) => self
                    .scene
                    .vectors()
                    .is_layer_dirty(id)
                    .then(|| {
                        self.scene
                            .vectors()
                            .layer_name(id)
                            .unwrap_or("Vector layer")
                            .to_owned()
                    })
                    .into_iter()
                    .collect(),
                None => self.scene.vectors().dirty_layer_names(),
            };
            if dirty_names.is_empty() && !self.close_guard.is_resuming_after_save() {
                self.close_guard.cancel();
                needs_repaint = true;
            } else if let Some(prompt) = self.close_guard.prompt(dirty_names) {
                let (prompt_action, _rect) = show_unsaved_changes_modal(ctx, &prompt);
                if let Some(act) = prompt_action {
                    needs_repaint |= self.apply_unsaved_prompt_action(ctx, act, frame);
                }
            }
        }
        let png_modal_open = *self.png_export.modal_state_mut().0;
        if png_modal_open {
            let preview_pending = self.build_pending_png_export();
            let has_colorbar = preview_pending
                .legend
                .as_ref()
                .is_some_and(|l| l.colorbar.is_some());
            let has_legend = preview_pending.legend.is_some();
            let has_kpi_table = preview_pending.kpi_table.is_some();
            let kpi_table_title = preview_pending.kpi_table.as_ref().map(|t| t.title.clone());
            let provenance_preview = preview_pending.provenance.clone();
            let crs_preview = Some(preview_pending.crs.primary_line());
            let export_busy = self.png_export.is_busy();
            let export_notice = self.png_export.last_notice().map(str::to_owned);
            let (export_open, export_opts) = self.png_export.modal_state_mut();
            let (png_action, _modal_rect) = show_export_png_window(
                ctx,
                export_open,
                export_opts,
                ExportPngWindowInputs {
                    has_colorbar,
                    has_legend,
                    has_kpi_table,
                    kpi_table_title: kpi_table_title.as_deref(),
                    provenance_preview: provenance_preview.as_deref(),
                    crs_preview: crs_preview.as_deref(),
                    busy: export_busy,
                    last_notice: export_notice.as_deref(),
                },
            );
            match png_action {
                Some(ExportPngUiAction::SaveAs) => {
                    let frozen = self.build_pending_png_export();
                    self.trigger_export_png_save_dialog(frozen, frame);
                    needs_repaint = true;
                }
                Some(ExportPngUiAction::ResetCaption) => {
                    let fresh = self.default_export_caption();
                    self.png_export.reset_caption(fresh);
                    needs_repaint = true;
                }
                None => {}
            }
        }
        if self.panels.export_geotiff.open {
            let layers = self.scene.overlays().layer_list_entries();
            let aois = self.scene.vectors().polygon_aoi_options();
            let bounds = self
                .panels
                .export_geotiff
                .sync_and_resolve_bounds(&layers, &aois);
            let progress = self.scene.geotiff_export().progress().cloned();
            let last_outcome = self.scene.geotiff_export().last_outcome().cloned();
            let viewport_bbox =
                matches!(bounds, crate::export::GeoTiffExportBounds::CurrentViewport)
                    .then(|| self.viewport.viewport_bbox(&self.camera))
                    .flatten();
            // Memoize pre-flight preview keyed on scene generation, layer,
            // bounds, and (when in CurrentViewport mode) viewport bbox bits so
            // opening the modal never projects AOI polygons at 60 FPS.
            let preview: Option<Result<crate::export::GeoTiffExportPreview, String>> =
                if let Some(id) = self.panels.export_geotiff.selected_layer {
                    let key = super::GeoTiffPreviewKey {
                        scene_generation: self.scene.scene_generation(),
                        layer_id: id,
                        bounds,
                        viewport_bbox_bits: viewport_bbox.map(|b| b.map(f64::to_bits)),
                    };
                    if progress.is_some()
                        && let Some((_, cached)) = self.geotiff_preview_cache.as_ref()
                    {
                        Some(cached.clone())
                    } else if let Some((cached_key, cached)) = self.geotiff_preview_cache.as_ref()
                        && *cached_key == key
                    {
                        Some(cached.clone())
                    } else {
                        let computed = self.scene.preview_geotiff_export(id, bounds, viewport_bbox);
                        self.geotiff_preview_cache = Some((key, computed.clone()));
                        Some(computed)
                    }
                } else {
                    self.geotiff_preview_cache = None;
                    None
                };
            let act = show_export_geotiff_modal(
                ctx,
                &mut self.panels.export_geotiff,
                &ExportGeoTiffInputs {
                    layers: &layers,
                    aois: &aois,
                    preview: preview.as_ref(),
                    progress: progress.as_ref(),
                    last_outcome: last_outcome.as_ref(),
                },
            );
            if act.cancel_export {
                self.scene.cancel_geotiff_export();
                needs_repaint = true;
            }
            if act.pick_save_path
                && let Some(layer_id) = self.panels.export_geotiff.selected_layer
            {
                let default_name = preview
                    .as_ref()
                    .and_then(|r| r.as_ref().ok())
                    .map(|p| {
                        let stem = crate::format::sanitize_filename_stem(
                            &p.layer_name,
                            "veldmap_export",
                            true,
                            None,
                        );
                        let lower = stem.to_ascii_lowercase();
                        if lower.ends_with(".tif") || lower.ends_with(".tiff") {
                            stem
                        } else {
                            format!("{stem}.tif")
                        }
                    })
                    .unwrap_or_else(|| "veldmap_export.tif".to_owned());
                let request = super::dialogs::PendingGeoTiffExport {
                    layer_id,
                    bounds,
                    compression: self.panels.export_geotiff.compression,
                    viewport_bbox,
                };
                self.trigger_export_geotiff_save_dialog(&default_name, request, frame);
                needs_repaint = true;
            }
        } else {
            self.geotiff_preview_cache = None;
        }
        if let Some((point, layers, vectors)) = self.scene.click_inspect_state() {
            use crate::ui::inspect_popover::{
                InspectPopoverAction, InspectPopoverView, show_inspect_popover,
            };
            let selected_feature = self.scene.selected_feature();
            if let Some(inspect_action) = show_inspect_popover(
                ctx,
                InspectPopoverView {
                    point,
                    layers,
                    vectors,
                    selected_feature,
                },
            ) {
                match inspect_action {
                    InspectPopoverAction::Close => {
                        self.scene.clear_click_inspect();
                    }
                    InspectPopoverAction::CopyCoordinates { label, text } => {
                        self.copy_coord_to_clipboard(ctx, label, text);
                    }
                    InspectPopoverAction::PlotTimeSeries { layer_id, point } => {
                        self.open_analytics_pixel(layer_id, point);
                    }
                    InspectPopoverAction::SelectFeature(feature_ref) => {
                        let _ = self.scene.select_feature(Some(feature_ref));
                    }
                }
                needs_repaint = true;
            }
        }
        needs_repaint
    }

    pub(super) fn show_sidebar_if_open(
        &mut self,
        ui: &mut egui::Ui,
        frame: &eframe::Frame,
    ) -> bool {
        if !self.panels.sidebar_open {
            return false;
        }
        let active_domain_pack = self.active_domain_pack();
        let saved_sites = self.storage.sites().to_vec();
        let layer_summaries = self.scene.overlays().layer_summaries_arc();
        let vector_summaries = self.scene.vectors().summaries();
        let xyz_overlays = self.scene.basemap().xyz_overlay_summaries();
        let xyz_profile_names = self.storage.settings().xyz.configured_profile_names();
        let visible_notices = self.restore_tracker.visible_notices();
        let (out, _panel_rect) = show_sidebar_panel(
            ui,
            SidebarInputs {
                active_domain_pack: &active_domain_pack,
                saved_sites: &saved_sites,
                offline_mode: self.scene.is_offline(),
                active_eo_tool: self.panels.eo_tools.active_tool,
                layer_summaries: &layer_summaries,
                vector_summaries: &vector_summaries,
                xyz_overlays: &xyz_overlays,
                xyz_profile_names: &xyz_profile_names,
                unavailable_notices: &visible_notices,
                layers_state: &mut self.panels.layers,
                state: &mut self.panels.sidebar,
            },
        );
        let mut needs_repaint = self.apply_sidebar_actions(out.sidebar_actions, frame);
        needs_repaint |= self.apply_layer_actions(out.layer_actions, frame);
        if out.close_requested {
            self.close_sidebar();
            needs_repaint = true;
        }
        needs_repaint
    }

    fn show_eo_tools_floating_if_open(
        &mut self,
        ctx: &egui::Context,
        frame: &eframe::Frame,
    ) -> bool {
        self.render_eo_tools_for_placement(ctx, None, frame, EoToolPlacement::Floating)
    }

    pub(super) fn show_eo_tools_docked_if_open(
        &mut self,
        ctx: &egui::Context,
        ui: &mut egui::Ui,
        frame: &eframe::Frame,
    ) -> bool {
        self.render_eo_tools_for_placement(ctx, Some(ui), frame, EoToolPlacement::DockedLeft)
    }

    fn render_eo_tools_for_placement(
        &mut self,
        ctx: &egui::Context,
        dock_ui: Option<&mut egui::Ui>,
        frame: &eframe::Frame,
        placement: EoToolPlacement,
    ) -> bool {
        if !self.panels.eo_tools.is_open() || self.panels.eo_tools.placement != placement {
            return false;
        }
        let prev_tool = self.panels.eo_tools.active_tool;
        let prev_placement = self.panels.eo_tools.placement;
        let layer_summaries = self.scene.overlays().layer_summaries_arc();
        let vector_summaries = self.scene.vectors().summaries();
        let xyz_overlays = self.scene.basemap().xyz_overlay_summaries();
        let xyz_profile_names = self.storage.settings().xyz.configured_profile_names();
        let visible_notices = self.restore_tracker.visible_notices();
        let stac_view = Some(
            self.scene
                .stac()
                .view_snapshot(&self.storage.settings().stac),
        );
        let inputs = EoToolsInputs {
            layer_summaries: &layer_summaries,
            vector_summaries: &vector_summaries,
            xyz_overlays: &xyz_overlays,
            xyz_profile_names: &xyz_profile_names,
            unavailable_notices: &visible_notices,
            stac: stac_view,
            draw_aoi_active: self.draw_aoi_active,
            layers_state: &mut self.panels.layers,
            stac_state: &mut self.panels.stac,
            state: &mut self.panels.eo_tools,
        };
        let rendered = match dock_ui {
            Some(ui) => show_eo_tools_docked(ui, inputs),
            None => show_eo_tools_floating(ctx, inputs),
        };
        let Some((out, _rect)) = rendered else {
            return false;
        };
        self.finish_eo_tools_output(ctx, frame, prev_tool, prev_placement, out)
    }

    fn finish_eo_tools_output(
        &mut self,
        ctx: &egui::Context,
        frame: &eframe::Frame,
        prev_tool: Option<EoToolKind>,
        prev_placement: EoToolPlacement,
        out: crate::ui::eo_tools::EoToolsFrameOutput,
    ) -> bool {
        let mut needs_repaint = self.apply_eo_tools_actions(out.eo_actions);
        needs_repaint |= self.apply_layer_actions(out.layer_actions, frame);
        needs_repaint |= self.apply_stac_actions(out.stac_actions, ctx, frame);
        if prev_tool != self.panels.eo_tools.active_tool
            || prev_placement != self.panels.eo_tools.placement
        {
            needs_repaint = true;
        }
        if prev_tool == Some(EoToolKind::StacBrowser)
            && !self.panels.eo_tools.is_tool_open(EoToolKind::StacBrowser)
        {
            self.cleanup_stac_transient_modes();
            needs_repaint = true;
        }
        if out.close_requested {
            self.close_eo_tools();
            needs_repaint = true;
        }
        needs_repaint
    }

    pub(super) fn show_timeline_ribbon(&mut self, ui: &mut egui::Ui) -> bool {
        let clock = self.scene.scene_clock();
        let active_date = clock.active_date();
        let (mut lo, mut hi) = match self.scene.overlays().timeline_date_bounds() {
            Some((lo, hi)) => (lo.min(active_date), hi.max(active_date)),
            None => (
                self.clock_anchor_date.add_days(-365).min(active_date),
                self.clock_anchor_date.max(active_date),
            ),
        };
        if let Some(cmp) = clock.comparison() {
            lo = lo.min(cmp.epoch_a_date()).min(cmp.epoch_b_date());
            hi = hi.max(cmp.epoch_a_date()).max(cmp.epoch_b_date());
        }
        let date_range = (lo, hi);
        let layer_summaries = self.scene.overlays().layer_summaries_arc();
        let context = project_timeline_ribbon_context(&layer_summaries);
        let (actions, _rect) = show_timeline_ribbon(
            ui,
            TimelineRibbonInputs {
                clock,
                date_range,
                context: &context,
            },
            &mut self.panels.timeline_ribbon,
        );
        self.apply_timeline_ribbon_actions(actions)
    }

    pub(super) fn show_context_drawer_if_open(
        &mut self,
        ui: &mut egui::Ui,
        frame: &eframe::Frame,
    ) -> bool {
        if !self.panels.context_drawer.open {
            return false;
        }
        let active_domain_pack = self.active_domain_pack();
        let layer_summaries = self.scene.overlays().layer_summaries_arc();
        let layers = self.scene.overlays().layer_list_entries();
        let aois = self.scene.vectors().polygon_aoi_options();
        let vector_summaries = self.scene.vectors().summaries();
        let xyz_overlays = self.scene.basemap().xyz_overlay_summaries();
        let xyz_profile_names = self.storage.settings().xyz.configured_profile_names();

        self.panels
            .context_drawer
            .reconcile(&layers, &aois, &vector_summaries);

        let parcel_table = if self.panels.context_drawer.tab == ContextDrawerTab::ParcelTable
            && let Some(vec_id) = self.panels.context_drawer.cadastral_vector_id
        {
            self.scene.vectors().parcel_table_view(vec_id)
        } else {
            None
        };

        let picked_point = self
            .scene
            .analytics()
            .picked_point()
            .map(|p| (p.lat, p.lon));
        let selected_feature = self.scene.selected_feature();
        let selected_polygon =
            selected_feature.and_then(|f| self.scene.analytics().polygon_for_feature(f));
        let prev_tab = self.panels.context_drawer.tab;

        let (actions, _rect) = show_context_drawer(
            ui,
            ContextDrawerInputs {
                active_domain_pack: &active_domain_pack,
                temporal_mode: self.scene.scene_clock().mode(),
                offline_mode: self.scene.is_offline(),
                layer_summaries: &layer_summaries,
                layers: &layers,
                aois: &aois,
                vector_summaries: &vector_summaries,
                xyz_overlays: &xyz_overlays,
                xyz_profile_names: &xyz_profile_names,
                parcel_table: parcel_table.as_ref(),
                running: self.scene.analytics().is_running(),
                progress: self.scene.analytics().progress(),
                result: self.scene.analytics().result(),
                result_vector_id: self.scene.analytics().result_vector_id(),
                last_error: self.scene.analytics().last_error(),
                picked_point,
                selected_feature,
                selected_polygon,
                hovered_polygon: self.scene.analytics().hovered_polygon_idx(),
            },
            &mut self.analytics_view,
            &mut self.panels.context_drawer,
        );
        let mut needs_repaint = self.apply_context_drawer_actions(actions, frame);
        if self.panels.context_drawer.tab != prev_tab {
            needs_repaint |= self.sync_analytics_choropleth();
        }
        needs_repaint
    }

    fn handle_viewport_collapsed(&mut self, frame: &eframe::Frame) -> bool {
        let was_positive = self.viewport.viewport_rect().is_some();
        self.scene.on_viewport_collapsed();
        self.viewport.clear_viewport();
        let mut needs_repaint = false;
        if let Some(err) = self
            .png_export
            .abort_unsubmitted_capture("Viewport is collapsed; cannot capture screenshot.")
        {
            self.set_status_notice(err);
            needs_repaint = true;
        }
        if was_positive {
            viewport_bridge::release_viewport_resources(frame);
        }
        needs_repaint
    }

    pub(super) fn show_globe_viewport(
        &mut self,
        ctx: &egui::Context,
        ui: &mut egui::Ui,
        frame: &eframe::Frame,
    ) -> (Option<egui::Rect>, bool) {
        let mut viewport_rect = None;
        let mut viewport_needs_repaint = false;
        let mut swipe_hud_mode = None;
        let swipe_entries = if self.swipe.is_active() {
            let (entries, changed) =
                reconcile_active_swipe_and_comparison(&mut self.scene, &mut self.swipe);
            if changed {
                self.persist_session_snapshot(false, &[]);
            }
            entries
        } else {
            Vec::new()
        };

        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(ui, |ui| {
                let available = ui.available_size();
                let (response, painter) =
                    ui.allocate_painter(available, egui::Sense::click_and_drag());
                let rect = response.rect;

                if rect.is_positive() {
                    viewport_rect = Some(rect);
                    let vp = viewport_pixels(ctx, rect);
                    let ppp = clamped_ppp(ctx);
                    let height_pt = f64::from(rect.height()).max(1.0);
                    self.viewport.record_viewport(rect, vp.height_px, vp.aspect);

                    // Open the Copy Coordinates popup strictly on clean
                    // secondary clicks over the globe (never over painted HUD
                    // cards or conflicting with secondary-drag heading rotation).
                    let open_coord_menu = if response.secondary_clicked()
                        && let Some(pos) = response.interact_pointer_pos()
                        && !self.viewport.is_over_hud(pos)
                    {
                        self.context_menu_geo =
                            self.viewport.probe_screen_pos(&self.camera, rect, pos);
                        Some(egui::SetOpenCommand::Bool(true))
                    } else {
                        None
                    };

                    if let Some((label, text)) = hud::show_coord_context_menu(
                        &response,
                        open_coord_menu,
                        self.context_menu_geo,
                        self.camera.center(),
                    ) {
                        self.copy_coord_to_clipboard(ctx, label, text);
                        viewport_needs_repaint = true;
                    }

                    let swipe_divider_x = self
                        .swipe
                        .is_active()
                        .then(|| vp.swipe_divider_x(self.swipe.split_t(), ppp));

                    let tool_mode = self.active_viewport_tool();
                    let edit_handles = if tool_mode == ViewportToolMode::EditVector {
                        self.scene.project_edit_handles(
                            &self.camera,
                            [rect.left(), rect.top(), rect.width(), rect.height()],
                            vp.aspect,
                        )
                    } else {
                        Vec::new()
                    };
                    let edit_draw_crosshair = tool_mode == ViewportToolMode::EditVector
                        && self.scene.vector_edit().tool() != VectorEditTool::SelectAndEdit;
                    if let Some(ev) = self.viewport.handle_viewport_input(
                        &mut self.camera,
                        ViewportInputCtx {
                            ctx,
                            response: &response,
                            rect,
                            tool_mode,
                            swipe_divider_x,
                            edit_handles: &edit_handles,
                            edit_draw_crosshair,
                        },
                    ) {
                        viewport_needs_repaint |= self.apply_viewport_event(ctx, ev, &edit_handles);
                    }

                    let m_per_pt = self.camera.metres_per_pixel(height_pt);
                    let show_graticule = self.storage.settings().show_graticule;
                    let snapshot = self.scene.snapshot_for_frame(
                        self.camera,
                        vp.width_px,
                        vp.height_px,
                        ppp,
                        show_graticule,
                    );
                    let swipe_render = self.swipe.to_render_state();

                    // Project de-collided vector labels and resolve swipe HUD
                    // mode once on the exact GPU-readback frame so exported
                    // PNGs match the live viewport pixel-for-pixel.
                    let rect_xywh = [rect.left(), rect.top(), rect.width(), rect.height()];
                    let vector_labels =
                        self.scene
                            .vectors()
                            .project_labels(&self.camera, rect_xywh, vp.aspect);
                    swipe_hud_mode = self.swipe.is_active().then(|| self.swipe_hud_mode());

                    if self.png_export.has_unsubmitted_capture() {
                        let export_labels =
                            png_export::build_export_vector_labels(&vector_labels, rect_xywh);
                        let export_swipe = swipe_hud_mode.as_ref().map(|mode| {
                            let (left_label, right_label) = mode.side_labels(&swipe_entries);
                            png_export::build_export_swipe_divider(
                                self.swipe.split_t(),
                                left_label,
                                right_label,
                            )
                        });
                        self.png_export.refresh_capture_metrics(
                            ppp,
                            m_per_pt,
                            self.camera.heading_deg(),
                            export_labels,
                            export_swipe,
                        );
                    }
                    let png_readback = self.png_export.take_bridge_for_callback();

                    // Register offscreen globe + 1:1 nearest composite paint callback.
                    painter.add(egui_wgpu::Callback::new_paint_callback(
                        rect,
                        GlobePaintCallback {
                            rect,
                            snapshot,
                            swipe: swipe_render,
                            png_readback,
                        },
                    ));

                    // Paint projected, bounding-box de-collided vector labels above
                    // the globe and below interactive HUD controls.
                    hud::paint_vector_labels(&painter, rect, &vector_labels);

                    if self.scene.vector_edit().is_active() {
                        let fresh_handles =
                            self.scene
                                .project_edit_handles(&self.camera, rect_xywh, vp.aspect);
                        hud::paint_edit_handles(&painter, rect, &fresh_handles);
                    }

                    // Paint HiDPI-snapped split-screen swipe curtain divider & handle.
                    if let Some(ref mode) = swipe_hud_mode {
                        let div_x = vp.swipe_divider_x(self.swipe.split_t(), ppp);
                        let hovered_or_drag = self.viewport.is_swipe_dragging()
                            || self.viewport.is_hovering_swipe_divider(&response, div_x);
                        hud::paint_swipe_curtain(
                            &painter,
                            rect,
                            div_x,
                            &swipe_entries,
                            mode,
                            hovered_or_drag,
                        );
                    }

                    // Floating dynamic metric scale bar, scientific colorbar, and basemap attribution pill.
                    let scale_rect = hud::paint_scale_bar(&painter, rect, m_per_pt);
                    let attr_rect = self
                        .scene
                        .basemap()
                        .attribution()
                        .and_then(|attr| hud::paint_attribution_badge(&painter, rect, &attr));
                    let colorbar_rect = self
                        .scene
                        .overlays()
                        .topmost_colorbar_info()
                        .and_then(|cb| hud::paint_colorbar(&painter, rect, scale_rect, &cb));
                    self.viewport
                        .set_hud_rects(scale_rect, attr_rect, colorbar_rect);
                } else {
                    viewport_needs_repaint |= self.handle_viewport_collapsed(frame);
                }
            });

        // Floating Swipe controls bar in its own Background-ordered Area.
        if let Some(rect) = viewport_rect
            && let Some(ref mode) = swipe_hud_mode
        {
            let (action, bar_rect) = hud::show_swipe_controls(ctx, rect, &swipe_entries, mode);
            self.viewport.set_swipe_bar_rect(Some(bar_rect));
            if let Some(act) = action {
                viewport_needs_repaint |= self.apply_swipe_action(act);
            }
        } else {
            self.viewport.set_swipe_bar_rect(None);
        }

        // Floating viewport Resolution / Metered HUD pill in top-left corner.
        if let Some(rect) = viewport_rect {
            let layer_summaries = self.scene.overlays().layer_summaries_arc();
            let viewport_mpp = self
                .camera
                .metres_per_pixel(self.viewport.viewport_height_px());
            let basemap_label = self.effective_basemap().label();
            let (hud_action, hud_rect) = show_resolution_metered_hud(
                ctx,
                rect,
                ResolutionHudInputs {
                    viewport_mpp,
                    layers: &layer_summaries,
                    basemap_label,
                    auto_stream_paused: self.scene.scene_clock().auto_stream_paused(),
                    offline_mode: self.scene.is_offline(),
                    offline_locked: self.scene.is_offline_locked(),
                    received_bytes: self.scene.received_bytes(),
                    swipe_active: self.swipe.is_active(),
                },
            );
            self.viewport.set_resolution_hud_rect(Some(hud_rect));
            if let Some(act) = hud_action {
                viewport_needs_repaint |= self.apply_timeline_ribbon_actions(vec![act]);
            }
        } else {
            self.viewport.set_resolution_hud_rect(None);
        }

        (viewport_rect, viewport_needs_repaint)
    }

    fn swipe_hud_mode(&self) -> hud::SwipeHudMode {
        match self.swipe.target() {
            super::swipe::AppSwipeTarget::BetweenLayers {
                left_layer,
                right_layer,
            } => hud::SwipeHudMode::BetweenLayers {
                left: left_layer,
                right: right_layer,
            },
            super::swipe::AppSwipeTarget::IntraLayerEpochs { layer_id, swapped } => {
                let summaries = self.scene.overlays().layer_summaries_arc();
                let mut layer_name = "Epochs".to_owned();
                let mut a_label = "Epoch A".to_owned();
                let mut b_label = "Epoch B".to_owned();
                if let Some(summary) = summaries.iter().find(|s| s.id == layer_id) {
                    layer_name = summary.name.clone();
                    match &summary.kind {
                        crate::layers::LayerSummaryKind::Timeline(tl) => {
                            if let Some(ref_idx) = tl.compare.ref_idx()
                                && let Some(ep_a) = tl.epochs.get(ref_idx)
                            {
                                a_label = ep_a.date_label.clone();
                            }
                            if let Some(ep_b) = tl.epochs.get(tl.active_idx) {
                                b_label = ep_b.date_label.clone();
                            }
                        }
                        crate::layers::LayerSummaryKind::CatalogMosaic(cm) => {
                            if let Some(ref d) = cm.epoch_a_date {
                                a_label = d.clone();
                            }
                            b_label = cm.epoch_b_date.clone();
                        }
                        _ => {}
                    }
                }
                let (left_label, right_label) = if swapped {
                    (b_label, a_label)
                } else {
                    (a_label, b_label)
                };
                hud::SwipeHudMode::IntraLayerEpochs {
                    layer_name,
                    left_label,
                    right_label,
                }
            }
        }
    }

    pub(super) fn handle_global_input_and_drops(&mut self, ctx: &egui::Context) -> bool {
        // Advance active quaternion camera flights (cap dt to 50 ms so a
        // frame hitch never jumps abruptly through a 0.6 s flight).
        let dt_s = f64::from(ctx.input(|i| i.stable_dt)).clamp(0.0, 0.05);
        self.camera.advance(dt_s);

        // Keyboard pan (`WASD`/Arrows), zoom (`+`/`-`), heading (`Q`/`E`), and
        // North reset (`N`) when no text field holds focus.
        let mut active = self
            .viewport
            .handle_keyboard_navigation(ctx, &mut self.camera, dt_s);

        // Global Escape dismissal runs ABOVE `!ctx.egui_wants_keyboard_input()`
        // so Escape dismisses modals/popups/omnibar even while a TextEdit has
        // focus, while yielding first to any active egui ComboBox/menu popup.
        if self.handle_global_escape(ctx) {
            active = true;
        }

        if !ctx.egui_wants_keyboard_input() {
            if ctx.input(|i| i.key_pressed(egui::Key::F1)) {
                self.panels.quick_help_open = !self.panels.quick_help_open;
                active = true;
            }
            if self.scene.vector_edit().is_active() && self.close_guard.pending().is_none() {
                if ctx.input(|i| i.key_pressed(egui::Key::Enter)) {
                    let _ = self
                        .scene
                        .mutate_vector_edit(|ed, vecs| ed.finish_draft(vecs));
                    self.panels.vector_editor.invalidate_drafts();
                    active = true;
                } else if ctx.input(|i| {
                    i.key_pressed(egui::Key::Delete) || i.key_pressed(egui::Key::Backspace)
                }) {
                    let _ = self
                        .scene
                        .mutate_vector_edit(|ed, vecs| ed.delete_selected_vertex(vecs));
                    active = true;
                } else if ctx.input(|i| {
                    (i.modifiers.ctrl || i.modifiers.command)
                        && !i.modifiers.shift
                        && i.key_pressed(egui::Key::Z)
                }) {
                    let _ = self.scene.mutate_vector_edit(|ed, vecs| ed.undo(vecs));
                    self.panels.vector_editor.invalidate_drafts();
                    active = true;
                } else if ctx.input(|i| {
                    (i.modifiers.ctrl || i.modifiers.command)
                        && ((i.modifiers.shift && i.key_pressed(egui::Key::Z))
                            || i.key_pressed(egui::Key::Y))
                }) {
                    let _ = self.scene.mutate_vector_edit(|ed, vecs| ed.redo(vecs));
                    self.panels.vector_editor.invalidate_drafts();
                    active = true;
                }
            }
            // `Ctrl+Shift+C` / `Cmd+Shift+C`: quick copy cursor (or center) DD coordinates.
            if ctx.input(|i| {
                (i.modifiers.ctrl || i.modifiers.command)
                    && i.modifiers.shift
                    && i.key_pressed(egui::Key::C)
            }) {
                let (label, (lat, lon)) = match self.viewport.cursor_geo() {
                    Some(pt) => ("Cursor DD", pt),
                    None => ("Center DD", self.camera.center()),
                };
                self.copy_coord_to_clipboard(ctx, label, format::format_signed_dd(lat, lon));
                active = true;
            }
        }

        // Handle OS drag-and-drop of local GeoTIFF/PNG/JPEG/GeoJSON/.veldmap.json files.
        let dropped_paths: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .filter(|p| !p.as_os_str().is_empty())
                .collect()
        });
        if !dropped_paths.is_empty() {
            self.open_user_paths(dropped_paths, None);
            active = true;
        }
        active
    }

    pub(super) fn show_system_fault_banner(&self, ui: &mut egui::Ui) -> bool {
        let gpu_fault = self.gpu_faults.summary();
        let storage_fault = self.storage.persistence_fault_summary();
        let action = ui::show_system_fault_banner(
            ui,
            gpu_fault
                .as_ref()
                .map(|(msg, is_lost)| (msg.as_str(), *is_lost)),
            storage_fault.as_deref(),
        );
        if action.dismiss_gpu {
            self.gpu_faults.dismiss();
        }
        if action.dismiss_storage {
            self.storage.dismiss_persistence_fault();
        }
        action.dismiss_gpu || action.dismiss_storage
    }
}

#[cfg(test)]
mod escape_stack_tests {
    use eframe::egui;

    use crate::omnibar::types::OnlineGeocodeStatus;
    use crate::ui::omnibar::{OmnibarInputs, OmnibarUiState, show_omnibar};

    use super::{
        EscapeDismissTarget, EscapeStackSnapshot, resolve_escape_target, take_global_escape_target,
    };

    fn escape_event() -> egui::Event {
        egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    #[test]
    fn escape_priority_stack_dismisses_strict_z_order_one_layer_per_press() {
        let mut stack = EscapeStackSnapshot {
            close_guard_open: true,
            crs_picker_open: true,
            export_png_open: true,
            export_geotiff_open: true,
            settings_open: true,
            quick_help_open: true,
            floating_eo_tools_open: true,
            omnibar_popup_open: true,
            viewport_tool_active: true,
            click_inspect_open: true,
        };

        let expected = [
            EscapeDismissTarget::CloseGuard,
            EscapeDismissTarget::CrsPicker,
            EscapeDismissTarget::ExportPng,
            EscapeDismissTarget::ExportGeoTiff,
            EscapeDismissTarget::Settings,
            EscapeDismissTarget::QuickHelp,
            EscapeDismissTarget::FloatingEoTools,
            EscapeDismissTarget::OmnibarPopup,
            EscapeDismissTarget::ViewportTool,
            EscapeDismissTarget::ClickInspect,
        ];

        for expected_target in expected {
            let actual = resolve_escape_target(stack);
            assert_eq!(actual, Some(expected_target));
            match expected_target {
                EscapeDismissTarget::CloseGuard => stack.close_guard_open = false,
                EscapeDismissTarget::CrsPicker => stack.crs_picker_open = false,
                EscapeDismissTarget::ExportPng => stack.export_png_open = false,
                EscapeDismissTarget::ExportGeoTiff => stack.export_geotiff_open = false,
                EscapeDismissTarget::Settings => stack.settings_open = false,
                EscapeDismissTarget::QuickHelp => stack.quick_help_open = false,
                EscapeDismissTarget::FloatingEoTools => stack.floating_eo_tools_open = false,
                EscapeDismissTarget::OmnibarPopup => stack.omnibar_popup_open = false,
                EscapeDismissTarget::ViewportTool => stack.viewport_tool_active = false,
                EscapeDismissTarget::ClickInspect => stack.click_inspect_open = false,
            }
        }
        assert_eq!(resolve_escape_target(stack), None);
    }

    #[test]
    fn escape_dismisses_modal_while_text_edit_focused_and_consumes_key_before_omnibar() {
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::fonts::build_font_definitions());
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0));
        let mut text = "47.2357".to_owned();
        let mut omnibar = OmnibarUiState::default();
        omnibar.query = "Rostov".to_owned();
        omnibar.popup_open = true;
        let status = OnlineGeocodeStatus::Idle;

        // Frame 1: focus a TextEdit so `egui_wants_keyboard_input()` becomes true.
        let mut out1 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(1.0),
                ..Default::default()
            },
            |ui| {
                egui::Panel::top("test_bar").show(ui, |ui| {
                    let resp = ui.text_edit_singleline(&mut text);
                    resp.request_focus();
                });
            },
        );
        out1.textures_delta.clear();

        // Frame 2: verify TextEdit holds focus (`egui_wants_keyboard_input()` is true),
        // then simulate pressing Escape with BOTH Settings modal AND Omnibar popup open.
        // Global Escape must dismiss Settings, consume Key::Escape, and NOT double-fire
        // into `show_omnibar` on the same frame.
        let mut dismissed: Option<EscapeDismissTarget> = None;
        let mut key_still_pressed_after_consume = true;
        let mut out2 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(1.016),
                events: vec![escape_event()],
                ..Default::default()
            },
            |ui| {
                let stack = EscapeStackSnapshot {
                    settings_open: true,
                    omnibar_popup_open: omnibar.popup_open,
                    ..EscapeStackSnapshot::default()
                };
                dismissed = take_global_escape_target(ui.ctx(), stack);
                key_still_pressed_after_consume = ui.input(|i| i.key_pressed(egui::Key::Escape));

                egui::Panel::top("test_bar").show(ui, |ui| {
                    let _ = ui.text_edit_singleline(&mut text);
                    let mut actions = Vec::new();
                    let _ = show_omnibar(
                        ui,
                        OmnibarInputs {
                            suggestions: &[],
                            gazetteer_count: 100,
                            online_enabled: false,
                            offline_mode: true,
                            online_status: &status,
                            geocoder_attribution: None,
                        },
                        &mut omnibar,
                        &mut actions,
                    );
                });
            },
        );
        out2.textures_delta.clear();

        assert_eq!(dismissed, Some(EscapeDismissTarget::Settings));
        assert!(
            !key_still_pressed_after_consume,
            "consumed Escape must not remain pressed on the same frame"
        );
        assert!(
            omnibar.popup_open,
            "Omnibar popup must NOT double-dismiss on the same frame as Settings modal"
        );
    }

    #[test]
    fn escape_yields_when_egui_popup_is_open() {
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::fonts::build_font_definitions());
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0));
        let popup_id = egui::Id::unique("test_open_combo_popup");

        // Frame 1: open a popup in egui's popup memory.
        let mut out1 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(1.0),
                ..Default::default()
            },
            |ui| {
                egui::Popup::open_id(ui.ctx(), popup_id);
            },
        );
        out1.textures_delta.clear();

        // Frame 2: with popup open, global Escape must return None and leave Escape unconsumed.
        let mut dismissed: Option<EscapeDismissTarget> = Some(EscapeDismissTarget::Settings);
        let mut escape_preserved = false;
        let mut out2 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(1.016),
                events: vec![escape_event()],
                ..Default::default()
            },
            |ui| {
                let stack = EscapeStackSnapshot {
                    settings_open: true,
                    quick_help_open: true,
                    ..EscapeStackSnapshot::default()
                };
                dismissed = take_global_escape_target(ui.ctx(), stack);
                escape_preserved = ui.input(|i| i.key_pressed(egui::Key::Escape));
            },
        );
        out2.textures_delta.clear();

        assert_eq!(dismissed, None);
        assert!(
            escape_preserved,
            "Escape must remain unconsumed when an egui popup is open"
        );
    }

    #[test]
    fn escape_consumes_key_but_keeps_in_flight_geotiff_export_modal_open() {
        use super::dismiss_export_geotiff_on_escape;

        let ctx = egui::Context::default();
        ctx.set_fonts(crate::fonts::build_font_definitions());
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0));
        let mut export_open = true;
        let mut dismissed: Option<EscapeDismissTarget> = None;
        let mut key_still_pressed = true;

        // While export is running (`in_flight == true`), Escape matches & consumes
        // at ExportGeoTiff (so Settings/QuickHelp/Omnibar below do not dismiss)
        // and leaves `export_open == true`.
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(1.0),
                events: vec![escape_event()],
                ..Default::default()
            },
            |ui| {
                let stack = EscapeStackSnapshot {
                    export_geotiff_open: export_open,
                    settings_open: true,
                    omnibar_popup_open: true,
                    ..EscapeStackSnapshot::default()
                };
                dismissed = take_global_escape_target(ui.ctx(), stack);
                key_still_pressed = ui.input(|i| i.key_pressed(egui::Key::Escape));
                if dismissed == Some(EscapeDismissTarget::ExportGeoTiff) {
                    let _ = dismiss_export_geotiff_on_escape(&mut export_open, true);
                }
            },
        );
        out.textures_delta.clear();

        assert_eq!(dismissed, Some(EscapeDismissTarget::ExportGeoTiff));
        assert!(
            !key_still_pressed,
            "Escape must be consumed while in-flight ExportGeoTiff modal blocks lower layers"
        );
        assert!(
            export_open,
            "in-flight Float32 GeoTIFF export modal must not close on Escape"
        );

        // Once export completes (`in_flight == false`), Escape closes the modal cleanly.
        assert!(dismiss_export_geotiff_on_escape(&mut export_open, false));
        assert!(!export_open);
    }

    #[test]
    fn removing_last_temporal_layer_in_intra_layer_swipe_clears_scene_clock_comparison() {
        use std::sync::Arc;
        use veldmap_core::budget::MemoryBudget;
        use veldmap_core::clock::UtcDate;
        use veldmap_core::sync::Wakeup;
        use veldmap_storage::StoragePaths;
        use veldmap_storage::test_support::TestTempDir;

        use crate::app::swipe::SwipeState;
        use crate::layers::{
            CatalogMosaicCompareMode, CatalogMosaicEdit, CatalogMosaicLens,
            CatalogMosaicOpenRequest, OverlayEdit,
        };
        use crate::scene::{OfflinePolicy, SceneState};
        use crate::storage::AppStorage;

        use super::reconcile_active_swipe_and_comparison;

        let dir = TestTempDir::new("layout-reconcile-swipe-clear-cmp");
        let paths = StoragePaths::with_root(dir.path());
        let wakeup: Wakeup = Arc::new(|| {});
        let mut storage = AppStorage::open(Arc::clone(&wakeup), Some(paths));
        let budget = MemoryBudget::default();
        let mut scene = SceneState::new(
            storage.settings().basemap_config(),
            None,
            storage.disk_cache(),
            storage.catalog_cache(),
            wakeup,
            &budget,
            OfflinePolicy::AirGapped,
        )
        .expect("scene init");

        let layer_id = scene
            .open_catalog_mosaic(CatalogMosaicOpenRequest {
                lens: CatalogMosaicLens::analytical("ndvi"),
                ..CatalogMosaicOpenRequest::default()
            })
            .expect("open catalog mosaic");
        let d_a = UtcDate::new(2024, 6, 1).expect("d_a");
        let d_b = UtcDate::new(2024, 7, 1).expect("d_b");
        assert!(scene.pin_scene_clock_comparison(d_a, d_b));
        assert!(scene.edit_overlay(
            layer_id,
            OverlayEdit::CatalogMosaic(CatalogMosaicEdit::SetCompareMode(
                CatalogMosaicCompareMode::EpochSwipe
            )),
        ));
        let mut swipe = SwipeState::default();
        swipe.activate_intra_layer(layer_id);

        // Removing the temporal layer while IntraLayerEpochs swipe is active exits swipe
        // AND clears scene_clock.comparison() so Compare A↔B is not stranded.
        assert!(scene.edit_overlay(layer_id, OverlayEdit::Remove));
        let (_, changed) = reconcile_active_swipe_and_comparison(&mut scene, &mut swipe);
        assert!(changed);
        assert!(!swipe.is_active());
        assert_eq!(
            scene.scene_clock().comparison(),
            None,
            "removing the last temporal layer during IntraLayerEpochs swipe must clear scene_clock.comparison()"
        );

        scene.begin_shutdown();
        storage.begin_shutdown();
        scene.close_uploads();
        scene.finish_shutdown();
        storage.finish_shutdown();
    }
}
