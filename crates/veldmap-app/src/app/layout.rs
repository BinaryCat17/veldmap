//! Frame UI layout, floating windows, collapsible workbench, globe viewport
//! painting, HUD overlays, fault banners, and global keyboard/drag-drop input
//! for [`VeldmapApp`].

use std::path::PathBuf;

use eframe::egui;
use eframe::egui_wgpu;
use veldmap_core::expr::DiffSign;

use crate::format;
use crate::layers::{
    CatalogMosaicCompareMode, LayerId, LayerListEntry, LayerSummary, LayerSummaryKind,
    TimelineCompareMode,
};
use crate::ui;
use crate::ui::dialogs::crs_picker::show_crs_picker_window;
use crate::ui::dialogs::export_geotiff::{ExportGeoTiffInputs, show_export_geotiff_modal};
use crate::ui::dialogs::export_png::{
    ExportPngUiAction, ExportPngWindowInputs, show_export_png_window,
};
use crate::ui::dialogs::inspect_popover::{
    InspectPopoverAction, InspectPopoverView, show_inspect_popover,
};
use crate::ui::dialogs::quick_help::show_quick_help_window;
use crate::ui::dialogs::settings::show_settings_window;
use crate::ui::hud;
use crate::ui::inspector::{InspectorInputs, InspectorTab, show_inspector_floating};
use crate::ui::layers::{LayersPanelInputs, count_visible_and_total_layers, show_layers_floating};
use crate::ui::omnibar::OmnibarInputs;
use crate::ui::shell::{
    ActiveModePill, LowAltBasemapBannerAction, ModePillAction, RightColumnAction,
    RightColumnInputs, SafeViewportInsets, TOP_CHROME_OFFSET_PT, ToolRailMode,
    any_imagery_layer_covers_viewport, paint_file_drop_overlay, should_show_low_alt_basemap_banner,
    show_low_alt_basemap_banner, show_mode_pill, show_right_control_column,
};
use crate::ui::timeline::{
    CompareDateFocus, TimelineInputs, TimelineSourceKind, archive_bounds_for_context,
    project_timeline_context, should_show_timeline, show_timeline,
};
use crate::ui::tools::band_math_builder::show_band_math_dialog;
use crate::ui::tools::stac::show_stac_dialog;
use crate::ui::tools::vector_editor::{show_feature_properties_card, show_unsaved_changes_modal};
use crate::ui::top_bar::{self, TopBarInputs};
use crate::vectors::{EditSavePolicy, VectorEditTool, VectorFormatKind};

use super::VeldmapApp;
use super::close_guard::PendingDestructiveAction;
use super::png_export;
use super::tools::ActiveTool;
use super::viewport_bridge::{self, GlobePaintCallback, clamped_ppp, viewport_pixels};
use super::viewport_input::{
    CtrlSSaveTarget, DesktopFileShortcut, ViewportInputCtx, ViewportToolMode,
    desktop_file_shortcut_from_input, resolve_ctrl_s_save_target, timeline_step_action_from_input,
};

/// Frame geometry and swipe metadata produced by [`VeldmapApp::show_globe_viewport`]
/// and consumed immediately after `CentralPanel` by floating dark-glass chrome.
pub(super) struct GlobeViewportFrame {
    pub(super) viewport_rect: Option<egui::Rect>,
    pub(super) needs_repaint: bool,
    pub(super) swipe_entries: Vec<LayerListEntry>,
    pub(super) swipe_hud_mode: Option<hud::SwipeHudMode>,
    pub(super) m_per_pt: f64,
}

/// Strict top-of-stack z-order dismissal targets handled by global `Escape`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EscapeDismissTarget {
    CloseGuard,
    CrsPicker,
    ExportPng,
    ExportGeoTiff,
    Settings,
    QuickHelp,
    StacDialog,
    BandMathDialog,
    FeatureProperties,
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
    stac_dialog_open: bool,
    band_math_dialog_open: bool,
    feature_properties_open: bool,
    omnibar_popup_open: bool,
    viewport_tool_active: bool,
    click_inspect_open: bool,
}

/// Resolve the single topmost dismissible target in strict z-order:
/// 1. `close_guard`
/// 2. Open modal dialogs (`crs_picker`, `export_png`, `export_geotiff`, `settings`, `quick_help`)
/// 3. Standalone creation dialogs (`StacDialog`, `BandMathDialog`)
/// 4. Floating `Feature Properties` card (when editing vector attributes)
/// 5. `omnibar.popup_open`
/// 6. Active exclusive viewport tool (`Measure` / `Edit` / `Swipe` / `DrawAoiBox`)
/// 7. `click_inspect_state`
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
    } else if stack.stac_dialog_open {
        Some(EscapeDismissTarget::StacDialog)
    } else if stack.band_math_dialog_open {
        Some(EscapeDismissTarget::BandMathDialog)
    } else if stack.feature_properties_open {
        Some(EscapeDismissTarget::FeatureProperties)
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

/// Reconcile `swipe` and `scene_clock.comparison()` against the current raster
/// overlay stack, clearing `scene_clock.comparison()` whenever no remaining
/// temporal layer holds an active comparison mode (covering Swipe, Fade, and
/// Δ Diff atomically).
fn reconcile_active_swipe_and_comparison(
    scene: &mut crate::scene::SceneState,
    swipe: &mut super::swipe::SwipeState,
) -> (Vec<crate::layers::LayerListEntry>, bool) {
    let entries = scene.overlays().layer_list_entries();
    let mut changed = if swipe.is_active() {
        swipe.reconcile_layers(&entries)
    } else {
        false
    };
    if scene.scene_clock().comparison().is_some() {
        let summaries = scene.overlays().layer_summaries_arc();
        let any_layer_comparing = summaries.iter().any(|s| match &s.kind {
            LayerSummaryKind::CatalogMosaic(cm) => {
                !matches!(cm.compare, CatalogMosaicCompareMode::Single)
            }
            LayerSummaryKind::Timeline(tl) => !matches!(tl.compare, TimelineCompareMode::Single),
            _ => false,
        });
        if !any_layer_comparing {
            changed |= scene.clear_scene_clock_comparison();
        }
    }
    (entries, changed)
}

/// Return the topmost temporal raster layer eligible for `Dates A↔B` Epoch
/// Swipe (`CatalogMosaic`, or a local `Timeline` with more than 1 epoch),
/// preferring visible layers over hidden fallbacks.
fn find_primary_swipe_temporal_layer(layers: &[LayerSummary]) -> Option<LayerId> {
    let is_multi_epoch_temporal = |layer: &&LayerSummary| match &layer.kind {
        LayerSummaryKind::CatalogMosaic(_) => true,
        LayerSummaryKind::Timeline(tl) => tl.epochs.len() > 1,
        _ => false,
    };
    layers
        .iter()
        .rev()
        .find(|layer| layer.visible && is_multi_epoch_temporal(layer))
        .or_else(|| layers.iter().rev().find(is_multi_epoch_temporal))
        .map(|layer| layer.id)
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
            // While `ActiveTool::DrawStacBox`, STAC is auto-collapsed so Esc cancels
            // `DrawStacBox` first and immediately restores the STAC dialog.
            stac_dialog_open: self.panels.stac_dialog_open
                && self.active_tool() != ActiveTool::DrawStacBox,
            band_math_dialog_open: self.panels.band_math_builder.open,
            feature_properties_open: self.scene.vector_edit().is_active()
                && self.panels.vector_editor.attributes_open,
            omnibar_popup_open: self.panels.top_bar.omnibar.popup_open
                || self.panels.top_bar.omnibar.has_focus,
            viewport_tool_active: self.active_tool() != ActiveTool::Navigate
                || self.is_compare_mode_active(),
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
                if !self.png_export.is_busy() {
                    self.png_export.close_modal();
                }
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
            EscapeDismissTarget::StacDialog => {
                self.close_stac_dialog();
            }
            EscapeDismissTarget::BandMathDialog => {
                self.close_band_math_dialog();
            }
            EscapeDismissTarget::FeatureProperties => {
                self.panels.vector_editor.attributes_open = false;
            }
            EscapeDismissTarget::OmnibarPopup => {
                self.panels.top_bar.omnibar.clear();
                self.panels.top_bar.omnibar.has_focus = false;
                self.panels.top_bar.omnibar.request_focus = false;
                self.scene.clear_online_geocode();
                self.omnibar_anchor = None;
            }
            EscapeDismissTarget::ViewportTool => {
                if self.active_tool() == ActiveTool::PickPixel {
                    self.set_pixel_pick_armed(false);
                } else if self.scene.vector_edit().is_active()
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
                } else if self.active_tool() != ActiveTool::Navigate {
                    self.set_viewport_tool(ViewportToolMode::Navigate, None);
                } else if self.is_compare_mode_active() {
                    let _ = self.exit_compare_mode();
                }
            }
            EscapeDismissTarget::ClickInspect => {
                self.scene.clear_click_inspect();
                self.click_inspect_anchor = None;
            }
        }
        true
    }

    fn show_floating_top_bar(
        &mut self,
        ctx: &egui::Context,
        viewport_rect: egui::Rect,
        frame: &eframe::Frame,
    ) -> (bool, egui::Rect) {
        let query = self.panels.top_bar.omnibar.query().to_owned();
        let _ = self.omnibar.update_local(
            &query,
            &self.storage.session().bookmarks,
            self.scene.vectors(),
        );
        let online_results = self.scene.geocoder().results_for_query(&query);
        let omnibar_suggestions = self.omnibar.merged_suggestions(online_results);
        let online_status = self.scene.geocoder().status_for_query(&query);
        let geocoder_attribution = self.scene.geocoder().attribution_for_query(&query);

        let settings = self.storage.settings();
        let layer_summaries = self.scene.overlays().layer_summaries_arc();
        let vector_summaries = self.scene.vectors().summaries();
        let xyz_overlays = self.scene.basemap().xyz_overlay_summaries();
        let (visible_source_count, total_source_count) =
            count_visible_and_total_layers(&layer_summaries, &vector_summaries, &xyz_overlays);

        let (top_bar_actions, bar_rect) = top_bar::show_top_bar(
            ctx,
            viewport_rect,
            TopBarInputs {
                adapter_label: &self.adapter_label,
                visible_source_count,
                total_source_count,
                raster_layer_count: self.scene.overlays().layer_count(),
                unavailable_layer_count: self.restore_tracker.unavailable_count(),
                layers_open: self.panels.layers_open,
                inspector_open: self.panels.inspector.open,
                settings_open: self.panels.settings.is_open(),
                help_open: self.panels.quick_help_open,
                recent_files: &self.storage.session().recent_files,
                bookmarks: &self.storage.session().bookmarks,
                omnibar: OmnibarInputs {
                    suggestions: &omnibar_suggestions,
                    gazetteer_count: if self.panels.top_bar.omnibar.popup_open
                        || !self.panels.top_bar.omnibar.query.trim().is_empty()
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
            &mut self.panels.top_bar,
        );
        let repaint = self.apply_top_bar_actions(ctx, top_bar_actions, frame);
        (repaint, bar_rect)
    }

    fn show_settings_if_open(&mut self, ctx: &egui::Context, frame: &eframe::Frame) -> bool {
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
            needs_repaint |= self.apply_settings_action(ctx, action, frame);
        }
        needs_repaint
    }

    pub(super) fn show_floating_windows(
        &mut self,
        ctx: &egui::Context,
        frame: &eframe::Frame,
    ) -> bool {
        let mut needs_repaint = self.show_settings_if_open(ctx, frame);
        if self.panels.quick_help_open {
            let prev_open = self.panels.quick_help_open;
            let _ =
                show_quick_help_window(ctx, &self.adapter_label, &mut self.panels.quick_help_open);
            if self.panels.quick_help_open != prev_open {
                needs_repaint = true;
            }
        }
        // Standalone `Order::Middle` Band Math Builder dialog (STAC is right-docked
        // in `show_floating_shell_chrome` mutually exclusively with Inspector).
        needs_repaint |= self.show_band_math_dialog_if_open(ctx, frame);
        if let Some(crs_action) = show_crs_picker_window(ctx, &mut self.panels.crs_picker) {
            needs_repaint |= self.apply_crs_picker_action(crs_action);
        }
        let safe_rect = self
            .viewport
            .safe_rect()
            .or_else(|| self.viewport.viewport_rect())
            .unwrap_or_else(|| ctx.content_rect());
        if self.scene.vector_edit().is_active() && self.panels.vector_editor.attributes_open {
            let editor_summary = self.scene.vector_editor_summary();
            let (editor_actions, _rect) = show_feature_properties_card(
                ctx,
                safe_rect,
                &editor_summary,
                &mut self.panels.vector_editor,
            );
            if !editor_actions.is_empty() {
                needs_repaint |= self.apply_vector_editor_actions(ctx, editor_actions, frame);
            }
        }
        if let Some(pending) = self.close_guard.pending() {
            let dirty_names: Vec<String> = match pending {
                PendingDestructiveAction::RemoveVectorLayer { id } => self
                    .scene
                    .vectors()
                    .is_layer_dirty(*id)
                    .then(|| {
                        self.scene
                            .vectors()
                            .layer_name(*id)
                            .unwrap_or("Vector layer")
                            .to_owned()
                    })
                    .into_iter()
                    .collect(),
                PendingDestructiveAction::NewWorkspace
                | PendingDestructiveAction::CloseApp
                | PendingDestructiveAction::ApplyProject { .. } => {
                    self.scene.vectors().unpersisted_vector_names()
                }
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
            let viewport_px = self.viewport.viewport_rect().map(|r| {
                let vp = viewport_pixels(ctx, r);
                (vp.width_px, vp.height_px)
            });
            let (export_open, export_opts) = self.png_export.modal_state_mut();
            let (png_action, _modal_rect) = show_export_png_window(
                ctx,
                export_open,
                export_opts,
                ExportPngWindowInputs {
                    viewport_px,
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
            let layer_summaries = self.scene.overlays().layer_summaries_arc();
            let layers = self.scene.overlays().layer_list_entries();
            let aois = self.scene.vectors().polygon_aoi_options();
            let bounds = self.panels.export_geotiff.sync_and_resolve_bounds(
                &layer_summaries,
                &layers,
                &aois,
            );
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
            let selected_feature = self.scene.selected_feature();
            if let Some(inspect_action) = show_inspect_popover(
                ctx,
                InspectPopoverView {
                    point,
                    layers,
                    vectors,
                    selected_feature,
                    safe_rect,
                    avoid_top_rect: self.viewport.mode_pill_rect(),
                    avoid_bottom_left_rect: self.viewport.bottom_left_hud_rect(),
                    anchor_pos: self.click_inspect_anchor,
                },
            ) {
                match inspect_action {
                    InspectPopoverAction::Close => {
                        self.scene.clear_click_inspect();
                        self.click_inspect_anchor = None;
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
                    InspectPopoverAction::ViewInTable(feature_ref) => {
                        self.open_inspector_table_for_feature(feature_ref);
                    }
                }
                needs_repaint = true;
            }
        }
        needs_repaint
    }

    fn show_floating_layers_if_open(
        &mut self,
        ctx: &egui::Context,
        viewport_rect: egui::Rect,
        frame: &eframe::Frame,
    ) -> (bool, Option<egui::Rect>) {
        if !self.panels.layers_open {
            return (false, None);
        }
        let active_basemap = self.effective_basemap();
        let settings = self.storage.settings();
        let custom_xyz_configured = settings
            .xyz
            .active_profile()
            .is_some_and(crate::storage::settings::XyzProfile::is_configured);
        let layer_summaries = self.scene.overlays().layer_summaries_arc();
        let vector_summaries = self.scene.vectors().summaries();
        let xyz_overlays = self.scene.basemap().xyz_overlay_summaries();
        let xyz_profile_names = settings.xyz.configured_profile_names();
        let visible_notices = self.restore_tracker.visible_notices();
        let timeline_zoom_cta_layer = if should_show_timeline(&layer_summaries, active_basemap) {
            let tl_ctx = project_timeline_context(&layer_summaries);
            match tl_ctx.active_temporal_layer {
                Some((id, true))
                    if tl_ctx.source_kind == TimelineSourceKind::CatalogMosaic
                        && tl_ctx.too_coarse
                        && tl_ctx.ticks.is_empty() =>
                {
                    Some(id)
                }
                _ => None,
            }
        } else {
            None
        };
        let (out, panel_rect) = show_layers_floating(
            ctx,
            viewport_rect,
            LayersPanelInputs {
                active_basemap,
                custom_xyz_configured,
                show_graticule: settings.show_graticule,
                layer_summaries: &layer_summaries,
                vector_summaries: &vector_summaries,
                xyz_overlays: &xyz_overlays,
                xyz_profile_names: &xyz_profile_names,
                unavailable_notices: &visible_notices,
                timeline_zoom_cta_layer,
                state: &mut self.panels.layers,
            },
        );
        let mut needs_repaint = self.apply_layer_actions(out.actions, frame);
        if out.close_requested {
            self.close_layers_panel();
            needs_repaint = true;
        }
        (needs_repaint, Some(panel_rect))
    }

    fn show_floating_stac_if_open(
        &mut self,
        ctx: &egui::Context,
        viewport_rect: egui::Rect,
        frame: &eframe::Frame,
    ) -> (bool, Option<egui::Rect>) {
        if !self.panels.stac_dialog_open {
            return (false, None);
        }
        let prev_open = self.panels.stac_dialog_open;
        let vector_summaries = self.scene.vectors().summaries();
        let draw_aoi_active = self.active_tool() == ActiveTool::DrawStacBox;
        let (stac_actions, panel_rect) = {
            let stac_view = self
                .scene
                .stac()
                .view_snapshot(&self.storage.settings().stac);
            show_stac_dialog(
                ctx,
                viewport_rect,
                &mut self.panels.stac_dialog_open,
                &stac_view,
                &vector_summaries,
                draw_aoi_active,
                &mut self.panels.stac,
            )
        };
        let mut needs_repaint = self.apply_stac_actions(stac_actions, ctx, frame);
        if prev_open && !self.panels.stac_dialog_open {
            self.cleanup_stac_transient_modes();
            needs_repaint = true;
        }
        (needs_repaint, panel_rect)
    }

    fn show_band_math_dialog_if_open(
        &mut self,
        ctx: &egui::Context,
        frame: &eframe::Frame,
    ) -> bool {
        if !self.panels.band_math_builder.open {
            return false;
        }
        let prev_open = self.panels.band_math_builder.open;
        let layer_summaries = self.scene.overlays().layer_summaries_arc();
        let (layer_actions, _rect) =
            show_band_math_dialog(ctx, &layer_summaries, &mut self.panels.band_math_builder);
        let mut needs_repaint = self.apply_layer_actions(layer_actions, frame);
        if self.panels.band_math_builder.open != prev_open {
            needs_repaint = true;
        }
        needs_repaint
    }

    fn show_floating_timeline_if_contextual(
        &mut self,
        ctx: &egui::Context,
        viewport_rect: egui::Rect,
        safe_rect: egui::Rect,
    ) -> (bool, Option<egui::Rect>) {
        let layer_summaries = self.scene.overlays().layer_summaries_arc();
        if !should_show_timeline(&layer_summaries, self.effective_basemap()) {
            let _ = self.scene.set_timeline_browse_window(None);
            return (false, None);
        }
        let clock = self.scene.scene_clock();
        let active_date = clock.active_date();
        let today = veldmap_core::clock::UtcDate::today_utc();
        let context = project_timeline_context(&layer_summaries);
        let archive_bounds = archive_bounds_for_context(&context, active_date, today);

        let date_range = match context.source_kind {
            TimelineSourceKind::LocalTimeline => {
                let (mut lo, mut hi) = archive_bounds;
                lo = lo.min(active_date);
                hi = hi.max(active_date);
                if let Some(cmp) = clock.comparison() {
                    lo = lo.min(cmp.epoch_a_date()).min(cmp.epoch_b_date());
                    hi = hi.max(cmp.epoch_a_date()).max(cmp.epoch_b_date());
                }
                (lo, hi)
            }
            TimelineSourceKind::CatalogMosaic | TimelineSourceKind::GibsViirsOnly => {
                self.panels.timeline.browse.resolve_window(
                    active_date,
                    archive_bounds.0,
                    archive_bounds.1,
                    clock.comparison(),
                )
            }
        };

        let browse_window_for_mosaic =
            (context.source_kind == TimelineSourceKind::CatalogMosaic).then_some(date_range);
        let mut repaint = self
            .scene
            .set_timeline_browse_window(browse_window_for_mosaic);

        let (actions, rect) = show_timeline(
            ctx,
            viewport_rect,
            safe_rect,
            TimelineInputs {
                clock,
                archive_bounds,
                date_range,
                context: &context,
            },
            &mut self.panels.timeline,
        );
        // If user shifted the browse window or picked a new span preset in the
        // Date & Period popover, propagate the updated window immediately to
        // live `CatalogTemporalMosaic` layers for Priority-2 tick enrichment.
        if context.source_kind == TimelineSourceKind::CatalogMosaic {
            let updated_range = self.panels.timeline.browse.resolve_window(
                active_date,
                archive_bounds.0,
                archive_bounds.1,
                clock.comparison(),
            );
            repaint |= self.scene.set_timeline_browse_window(Some(updated_range));
        }
        repaint |= self.apply_timeline_actions(actions);
        (repaint, Some(rect))
    }

    fn show_floating_inspector_if_open(
        &mut self,
        ctx: &egui::Context,
        viewport_rect: egui::Rect,
        frame: &eframe::Frame,
    ) -> (bool, Option<egui::Rect>) {
        if !self.panels.inspector.open {
            return (false, None);
        }
        let layer_summaries = self.scene.overlays().layer_summaries_arc();
        let layers = self.scene.overlays().layer_list_entries();
        let aois = self.scene.vectors().polygon_aoi_options();
        let vector_summaries = self.scene.vectors().summaries();

        self.panels
            .inspector
            .reconcile(&layer_summaries, &layers, &aois, &vector_summaries);

        let parcel_table = if self.panels.inspector.tab == InspectorTab::Table
            && let Some(vec_id) = self.panels.inspector.table_vector_id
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
        let prev_tab = self.panels.inspector.tab;

        let (actions, rect) = show_inspector_floating(
            ctx,
            viewport_rect,
            InspectorInputs {
                offline_mode: self.scene.is_offline(),
                layer_summaries: &layer_summaries,
                layers: &layers,
                aois: &aois,
                vector_summaries: &vector_summaries,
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
            &mut self.panels.inspector,
        );
        let mut needs_repaint = self.apply_inspector_actions(actions, frame);
        self.sync_pixel_pick_from_ui();
        if self.panels.inspector.tab != prev_tab {
            if self.panels.inspector.tab != InspectorTab::Analytics {
                self.set_pixel_pick_armed(false);
            }
            needs_repaint |= self.sync_analytics_choropleth();
        }
        (needs_repaint, rect)
    }

    /// Render ALL floating dark-glass shell chrome (`Order::Background` +
    /// `.interactable(true)`) strictly AFTER `CentralPanel`, anchored to
    /// `viewport_rect`, collecting every floating rect into `ViewportInteraction`
    /// and computing live-rect collision-free `SafeViewportInsets`.
    pub(super) fn show_floating_shell_chrome(
        &mut self,
        ctx: &egui::Context,
        viewport_rect: egui::Rect,
        frame: &eframe::Frame,
        swipe_entries: &[LayerListEntry],
        swipe_hud_mode: Option<&hud::SwipeHudMode>,
        m_per_pt: f64,
    ) -> bool {
        let mut needs_repaint = false;

        // 1. Floating 3-zone Top Bar.
        self.reconcile_stale_omnibar_query();
        let (bar_repaint, bar_rect) = self.show_floating_top_bar(ctx, viewport_rect, frame);
        needs_repaint |= bar_repaint;
        self.viewport.push_hud_rect(bar_rect);

        // Re-reconcile `< 1180 pt` opposite-panel auto-collapse immediately
        // after Top Bar toggles so opening `[Inspector]` while `Layers` is open
        // collapses `Layers` on the exact same frame (no 1-frame double-drawer flash).
        needs_repaint |= self.reconcile_narrow_panels(ctx);

        // 2. Floating Left Layers card & Right Inspector card.
        let (left_repaint, left_rect) =
            self.show_floating_layers_if_open(ctx, viewport_rect, frame);
        needs_repaint |= left_repaint;
        if let Some(r) = left_rect {
            self.viewport.push_hud_rect(r);
        }

        let (right_repaint, right_rect) = if self.panels.inspector.open {
            self.show_floating_inspector_if_open(ctx, viewport_rect, frame)
        } else {
            self.show_floating_stac_if_open(ctx, viewport_rect, frame)
        };
        needs_repaint |= right_repaint;
        if let Some(r) = right_rect {
            self.viewport.push_hud_rect(r);
        }

        // 3. Right-Edge Control Column (North Compass + Vertical Tool Rail).
        let layer_summaries = self.scene.overlays().layer_summaries_arc();
        let compare_bar_mode = self.build_compare_bar_mode(&layer_summaries);
        let right_edge_x = right_rect.map_or(viewport_rect.right(), |r| r.left());
        let active_rail = match self.active_viewport_tool() {
            ViewportToolMode::Navigate if compare_bar_mode.is_some() => ToolRailMode::Swipe,
            ViewportToolMode::Navigate | ViewportToolMode::DrawAoiBox => ToolRailMode::Select,
            ViewportToolMode::Measure => ToolRailMode::Measure,
            ViewportToolMode::EditVector => ToolRailMode::Edit,
            ViewportToolMode::Swipe => ToolRailMode::Swipe,
        };
        let (col_actions, col_rects) = show_right_control_column(
            ctx,
            viewport_rect,
            right_edge_x,
            RightColumnInputs {
                heading_deg: self.camera.heading_deg(),
                active_tool: active_rail,
                swipe_enabled: self.scene.overlays().layer_count() > 0
                    || compare_bar_mode.is_some(),
                has_unsaved_edits: self.scene.vectors().has_unpersisted_vector_edits(),
            },
        );
        let right_col_left = col_rects
            .iter()
            .map(|r| r.left())
            .reduce(f32::min)
            .unwrap_or(right_edge_x - 50.0);
        for r in col_rects {
            self.viewport.push_hud_rect(r);
        }
        for act in col_actions {
            match act {
                RightColumnAction::ResetNorth => {
                    self.viewport.cancel_smooth_zoom();
                    self.camera.reset_north();
                    needs_repaint = true;
                }
                RightColumnAction::SelectTool(ToolRailMode::Select) => {
                    self.set_viewport_tool(ViewportToolMode::Navigate, None);
                    needs_repaint = true;
                }
                RightColumnAction::SelectTool(ToolRailMode::Measure) => {
                    self.toggle_measure_tool();
                    needs_repaint = true;
                }
                RightColumnAction::SelectTool(ToolRailMode::Edit) => {
                    self.toggle_vector_editor();
                    needs_repaint = true;
                }
                RightColumnAction::SelectTool(ToolRailMode::Swipe) => {
                    self.toggle_swipe_tool();
                    needs_repaint = true;
                }
                RightColumnAction::ZoomIn | RightColumnAction::ZoomOut => {
                    let zoom_in = matches!(act, RightColumnAction::ZoomIn);
                    let safe_center = self.viewport.safe_rect().unwrap_or(viewport_rect).center();
                    let height_pt = f64::from(viewport_rect.height()).max(1.0);
                    let hold_x = f64::from(safe_center.x - viewport_rect.center().x) / height_pt;
                    let hold_y = f64::from(safe_center.y - viewport_rect.center().y) / height_pt;
                    self.viewport
                        .trigger_smooth_zoom_2x(&mut self.camera, zoom_in, hold_x, hold_y);
                    needs_repaint = true;
                }
            }
        }

        // 4. Compute safe insets (top / left / right) before placing Mode Pill,
        //    Provenance Pill, and Contextual Timeline.
        let mut safe_insets = SafeViewportInsets {
            left: left_rect.map_or(0.0, |r| (r.right() - viewport_rect.left() + 8.0).max(0.0)),
            right: (viewport_rect.right() - right_col_left + 8.0).max(0.0),
            top: TOP_CHROME_OFFSET_PT,
            bottom: 0.0,
        };
        let upper_safe_rect = safe_insets.safe_rect(viewport_rect);

        // 5. Unified Top-Center Mode Pill (rendered for exclusive tools and Compare Mode,
        //    including Dates Fade / Δ Diff so `Done` always exits Compare cleanly).
        let layer_summaries = self.scene.overlays().layer_summaries_arc();
        let compare_bar_mode = self.build_compare_bar_mode(&layer_summaries);
        let mode_pill_rect = match self.active_viewport_tool() {
            ViewportToolMode::Navigate => {
                if let Some(ref cmp_mode) = compare_bar_mode {
                    let primary_temporal_layer =
                        find_primary_swipe_temporal_layer(&layer_summaries);
                    let (acts, rect) = show_mode_pill(
                        ctx,
                        viewport_rect,
                        upper_safe_rect,
                        ActiveModePill::Compare {
                            mode: cmp_mode,
                            layers: swipe_entries,
                            primary_temporal_layer,
                        },
                    );
                    self.viewport.push_hud_rect(rect);
                    for act in acts {
                        if let ModePillAction::Swipe(s_act) = act {
                            needs_repaint |= self.apply_swipe_action(s_act);
                        }
                    }
                    Some(rect)
                } else {
                    None
                }
            }
            ViewportToolMode::Measure => {
                let summary = self.scene.measure().summary();
                let (acts, rect) = show_mode_pill(
                    ctx,
                    viewport_rect,
                    upper_safe_rect,
                    ActiveModePill::Measure {
                        summary,
                        notice: self.panels.measure.notice(),
                    },
                );
                self.viewport.push_hud_rect(rect);
                for act in acts {
                    if let ModePillAction::Measure(m_act) = act {
                        needs_repaint |= self.apply_measure_action(m_act, frame);
                    }
                }
                Some(rect)
            }
            ViewportToolMode::Swipe => {
                if let Some(ref cmp_mode) = compare_bar_mode {
                    let primary_temporal_layer =
                        find_primary_swipe_temporal_layer(&layer_summaries);
                    let (acts, rect) = show_mode_pill(
                        ctx,
                        viewport_rect,
                        upper_safe_rect,
                        ActiveModePill::Compare {
                            mode: cmp_mode,
                            layers: swipe_entries,
                            primary_temporal_layer,
                        },
                    );
                    self.viewport.push_hud_rect(rect);
                    for act in acts {
                        if let ModePillAction::Swipe(s_act) = act {
                            needs_repaint |= self.apply_swipe_action(s_act);
                        }
                    }
                    Some(rect)
                } else {
                    None
                }
            }
            ViewportToolMode::EditVector => {
                let editor_summary = self.scene.vector_editor_summary();
                let vector_summaries = self.scene.vectors().summaries();
                let (acts, rect) = show_mode_pill(
                    ctx,
                    viewport_rect,
                    upper_safe_rect,
                    ActiveModePill::EditVector {
                        summary: &editor_summary,
                        vector_layers: &vector_summaries,
                        attributes_open: self.panels.vector_editor.attributes_open,
                    },
                );
                self.viewport.push_hud_rect(rect);
                let mut edit_actions = Vec::new();
                for act in acts {
                    match act {
                        ModePillAction::Edit(ea) => edit_actions.push(ea),
                        ModePillAction::ToggleEditAttributes => {
                            self.panels.vector_editor.attributes_open =
                                !self.panels.vector_editor.attributes_open;
                            needs_repaint = true;
                        }
                        _ => {}
                    }
                }
                if !edit_actions.is_empty() {
                    needs_repaint |= self.apply_vector_editor_actions(ctx, edit_actions, frame);
                }
                Some(rect)
            }
            ViewportToolMode::DrawAoiBox => {
                let (acts, rect) = show_mode_pill(
                    ctx,
                    viewport_rect,
                    upper_safe_rect,
                    ActiveModePill::DrawAoiBox,
                );
                self.viewport.push_hud_rect(rect);
                for act in acts {
                    if matches!(act, ModePillAction::CancelDrawAoiBox) {
                        self.set_viewport_tool(ViewportToolMode::Navigate, None);
                        needs_repaint = true;
                    }
                }
                Some(rect)
            }
        };

        // 5b. Contextual Low-Altitude Blue Marble Onboarding Banner (ONLY when
        //     zoomed < 400 km over bare bundled Blue Marble while online with
        //     zero imagery layers covering the viewport, no active Mode Pill,
        //     and not dismissed).
        let active_basemap = self.effective_basemap();
        let has_visible_xyz_overlay = self
            .scene
            .basemap()
            .xyz_overlay_summaries()
            .iter()
            .any(|x| x.visible);
        let half_span_deg =
            (m_per_pt * f64::from(viewport_rect.height().max(viewport_rect.width())) * 0.5)
                / 111_320.0;
        let has_visible_imagery = any_imagery_layer_covers_viewport(
            &layer_summaries,
            has_visible_xyz_overlay,
            self.camera.center(),
            half_span_deg,
        );
        let mut banner_rect: Option<egui::Rect> = None;
        if mode_pill_rect.is_none()
            && should_show_low_alt_basemap_banner(
                active_basemap,
                self.camera.height_m(),
                has_visible_imagery,
                self.scene.is_offline(),
                self.panels.low_alt_basemap_banner_dismissed,
            )
        {
            let (banner_action, rect) =
                show_low_alt_basemap_banner(ctx, viewport_rect, upper_safe_rect, mode_pill_rect);
            if let Some(rect) = rect {
                self.viewport.push_hud_rect(rect);
                banner_rect = Some(rect);
            }
            if let Some(act) = banner_action {
                match act {
                    LowAltBasemapBannerAction::StreamLiveSentinel2 => {
                        if self.add_live_sentinel2() {
                            self.persist_session_snapshot(&[]);
                        }
                    }
                    LowAltBasemapBannerAction::SelectBasemap(selection) => {
                        let _ = self.apply_active_basemap(selection);
                    }
                    LowAltBasemapBannerAction::Dismiss => {
                        self.panels.low_alt_basemap_banner_dismissed = true;
                    }
                }
                needs_repaint = true;
            }
        }

        let effective_top_rect = mode_pill_rect.or(banner_rect);
        if self.viewport.record_mode_pill_rect(effective_top_rect) && swipe_hud_mode.is_some() {
            needs_repaint = true;
        }

        // 6. Slim Top-Left Provenance Pill (ONLY when an analytical raster/mosaic
        //    is visible AND Compare Mode is inactive so it never collides with the
        //    Compare Bar or Left/Right swipe curtain badges).
        if compare_bar_mode.is_none() {
            let viewport_mpp = self
                .camera
                .metres_per_pixel(self.viewport.viewport_height_px());
            let (prov_rect, prov_action) = hud::show_provenance_pill(
                ctx,
                viewport_rect,
                upper_safe_rect,
                effective_top_rect,
                viewport_mpp,
                &layer_summaries,
            );
            if let Some(rect) = prov_rect {
                self.viewport.push_hud_rect(rect);
            }
            if let Some(hud::ProvenancePillAction::JumpToDate(date)) = prov_action
                && self.apply_ribbon_active_date(date)
            {
                self.persist_session_snapshot(&[]);
                needs_repaint = true;
            }
        }

        // 7. Contextual Floating Timeline (ONLY when temporal layer or NASA GIBS VIIRS active).
        let (tl_repaint, timeline_rect) =
            self.show_floating_timeline_if_contextual(ctx, viewport_rect, upper_safe_rect);
        needs_repaint |= tl_repaint;
        self.viewport.record_timeline_rect(timeline_rect);
        if let Some(tl_rect) = timeline_rect {
            self.viewport.push_hud_rect(tl_rect);
            safe_insets.bottom = (viewport_rect.bottom() - tl_rect.top() + 8.0).max(0.0);
        }

        // Record settled safe globe rect for `dev_remote` and inset-aware camera focus.
        let settled_safe_rect = safe_insets.safe_rect(viewport_rect);
        self.viewport.record_safe_rect(settled_safe_rect);

        // 8. Paint Scale Bar & Colorbar on `LayerId::background()` using exact
        //    live `timeline_rect` clearance so they stack cleanly above
        //    `timeline_rect.top() - 8` whenever Timeline horizontally encroaches.
        let bg_painter = ctx
            .layer_painter(egui::LayerId::background())
            .with_clip_rect(viewport_rect);
        let colorbar = self.scene.overlays().topmost_colorbar_info();
        let (scale_rect, colorbar_rect) = hud::paint_bottom_left_huds(
            &bg_painter,
            viewport_rect,
            upper_safe_rect,
            timeline_rect,
            m_per_pt,
            colorbar.as_ref(),
        );
        let mut bl_union: Option<egui::Rect> = None;
        if let Some(sr) = scale_rect {
            self.viewport.push_hud_rect(sr);
            bl_union = Some(sr);
        }
        if let Some(cr) = colorbar_rect {
            self.viewport.push_hud_rect(cr);
            bl_union = Some(bl_union.map_or(cr, |prev| prev.union(cr)));
        }
        self.viewport.record_bottom_left_hud_rect(bl_union);

        // 9. Translucent drop-target ring when dragging OS files over window.
        paint_file_drop_overlay(ctx, settled_safe_rect);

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
    ) -> GlobeViewportFrame {
        let mut viewport_rect = None;
        let mut viewport_needs_repaint = false;
        let mut swipe_hud_mode = None;
        let mut m_per_pt = 0.0;
        let swipe_entries =
            if self.swipe.is_active() || self.scene.scene_clock().comparison().is_some() {
                let (entries, changed) =
                    reconcile_active_swipe_and_comparison(&mut self.scene, &mut self.swipe);
                if !self.is_compare_mode_active() {
                    self.suspended_compare_dates = None;
                }
                if changed {
                    self.persist_session_snapshot(&[]);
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
                    // secondary clicks over the unobstructed globe (never over
                    // floating dark-glass cards, painted HUDs, or secondary-drag).
                    let open_coord_menu = if response.secondary_clicked()
                        && let Some(pos) = response.interact_pointer_pos()
                        && self.viewport.is_unobstructed_globe_pos(ctx, pos)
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
                    let edit_draw_crosshair = (tool_mode == ViewportToolMode::EditVector
                        && self.scene.vector_edit().tool() != VectorEditTool::SelectAndEdit)
                        || self.is_pixel_pick_armed();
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

                    // Clear previous frame's HUD rects right after input handling
                    // so every floating Area and painted HUD registers fresh rects
                    // for this frame.
                    self.viewport.clear_hud_rects();

                    m_per_pt = self.camera.metres_per_pixel(height_pt);
                    let show_graticule = self.storage.settings().show_graticule;
                    let show_stac_overlays = self.panels.stac_dialog_open
                        || self.active_tool() == super::tools::ActiveTool::DrawStacBox;
                    let snapshot = self.scene.snapshot_for_frame(
                        self.camera,
                        vp.width_px,
                        vp.height_px,
                        ppp,
                        show_graticule,
                        show_stac_overlays,
                    );
                    let swipe_render = self.swipe.to_render_state();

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
                    // the globe and below interactive floating chrome.
                    hud::paint_vector_labels(&painter, rect, &vector_labels);

                    if self.scene.vector_edit().is_active() {
                        let fresh_handles =
                            self.scene
                                .project_edit_handles(&self.camera, rect_xywh, vp.aspect);
                        let hover_pos = response
                            .hover_pos()
                            .filter(|&p| self.viewport.is_unobstructed_globe_pos(ctx, p));
                        hud::paint_edit_handles(&painter, rect, &fresh_handles, hover_pos);
                    }

                    if self.scene.measure().is_active() {
                        let hover_pos = response
                            .hover_pos()
                            .filter(|&p| self.viewport.is_unobstructed_globe_pos(ctx, p));
                        let cursor_geo = hover_pos
                            .and_then(|p| self.viewport.probe_screen_pos(&self.camera, rect, p));
                        let measure_overlay = self.scene.measure().project_overlay(
                            &self.camera,
                            rect_xywh,
                            vp.aspect,
                            cursor_geo,
                            hover_pos.map(|p| [p.x, p.y]),
                        );
                        let mut measure_safe = self.viewport.safe_rect().unwrap_or(rect);
                        if let Some(pill_rect) = self.viewport.mode_pill_rect() {
                            measure_safe.min.y = measure_safe
                                .min
                                .y
                                .max(pill_rect.bottom() + 6.0)
                                .min(measure_safe.max.y);
                        }
                        hud::paint_measure_overlay(&painter, measure_safe, &measure_overlay);
                    }

                    // Paint HiDPI-snapped inset-aware split-screen swipe curtain divider & handle.
                    if let Some(ref mode) = swipe_hud_mode {
                        let div_x = vp.swipe_divider_x(self.swipe.split_t(), ppp);
                        let hovered_or_drag = self.viewport.is_swipe_dragging()
                            || self.viewport.is_hovering_swipe_divider(&response, div_x);
                        let curtain_safe = self.viewport.safe_rect().unwrap_or(rect);
                        let mode_pill_bottom = self.viewport.mode_pill_rect().map(|r| r.bottom());
                        hud::paint_swipe_curtain(
                            &painter,
                            rect,
                            curtain_safe,
                            mode_pill_bottom,
                            div_x,
                            &swipe_entries,
                            mode,
                            hovered_or_drag,
                        );
                    }
                } else {
                    viewport_needs_repaint |= self.handle_viewport_collapsed(frame);
                }
            });

        GlobeViewportFrame {
            viewport_rect,
            needs_repaint: viewport_needs_repaint,
            swipe_entries,
            swipe_hud_mode,
            m_per_pt,
        }
    }

    fn build_compare_bar_mode(
        &self,
        layer_summaries: &[LayerSummary],
    ) -> Option<hud::CompareBarMode> {
        if self.swipe.is_active() {
            match self.swipe.target() {
                super::swipe::AppSwipeTarget::BetweenLayers {
                    left_layer,
                    right_layer,
                } => {
                    return Some(hud::CompareBarMode::Layers {
                        left: left_layer,
                        right: right_layer,
                    });
                }
                super::swipe::AppSwipeTarget::IntraLayerEpochs { layer_id, swapped } => {
                    let mut is_catalog = true;
                    let mut supports_scalar_diff = false;
                    let mut supports_cross_fade = true;
                    let mut a_label = "Epoch A".to_owned();
                    let mut b_label = "Epoch B".to_owned();
                    if let Some(summary) = layer_summaries.iter().find(|s| s.id == layer_id) {
                        match &summary.kind {
                            LayerSummaryKind::CatalogMosaic(cm) => {
                                is_catalog = true;
                                supports_scalar_diff =
                                    cm.lens.is_analytical() && cm.band_math.is_scalar;
                                supports_cross_fade = true;
                                if let Some(ref d) = cm.epoch_a_date {
                                    a_label = d.clone();
                                }
                                b_label = cm.epoch_b_date.clone();
                            }
                            LayerSummaryKind::Timeline(tl) => {
                                is_catalog = false;
                                supports_scalar_diff = tl.supports_scalar_diff;
                                supports_cross_fade = tl.supports_cross_fade;
                                if let Some(ref_idx) = tl.compare.ref_idx()
                                    && let Some(ep_a) = tl.epochs.get(ref_idx)
                                {
                                    a_label = ep_a.date_label.clone();
                                }
                                if let Some(ep_b) = tl.epochs.get(tl.active_idx) {
                                    b_label = ep_b.date_label.clone();
                                }
                            }
                            _ => {}
                        }
                    }
                    let (left_label, right_label) = if swapped {
                        (b_label, a_label)
                    } else {
                        (a_label, b_label)
                    };
                    return Some(hud::CompareBarMode::Dates {
                        layer_id,
                        is_catalog,
                        supports_scalar_diff,
                        supports_cross_fade,
                        mode: hud::CompareDatesMode::Swipe {
                            left_label,
                            right_label,
                            swapped,
                        },
                    });
                }
            }
        }

        let cmp = self.scene.scene_clock().comparison()?;
        let default_a = cmp.epoch_a_date().format_iso();
        let default_b = cmp.epoch_b_date().format_iso();
        let comparing = layer_summaries.iter().rev().find(|s| match &s.kind {
            LayerSummaryKind::CatalogMosaic(cm) => {
                !matches!(cm.compare, CatalogMosaicCompareMode::Single)
            }
            LayerSummaryKind::Timeline(tl) => !matches!(tl.compare, TimelineCompareMode::Single),
            _ => false,
        })?;
        match &comparing.kind {
            LayerSummaryKind::CatalogMosaic(cm) => {
                let supports_scalar_diff = cm.lens.is_analytical() && cm.band_math.is_scalar;
                let supports_cross_fade = true;
                let date_a = cm.epoch_a_date.clone().unwrap_or(default_a);
                let date_b = cm.epoch_b_date.clone();
                let mode = match cm.compare {
                    CatalogMosaicCompareMode::CrossFade { blend_t } => {
                        hud::CompareDatesMode::Fade {
                            blend_t,
                            date_a,
                            date_b,
                        }
                    }
                    CatalogMosaicCompareMode::ScalarDiff => hud::CompareDatesMode::ScalarDiff {
                        diff_sign: cm.band_math.diff_sign,
                        colormap: cm.diff_colormap,
                        invert_colormap: cm.diff_invert_colormap,
                    },
                    CatalogMosaicCompareMode::EpochSwipe | CatalogMosaicCompareMode::Single => {
                        hud::CompareDatesMode::Swipe {
                            left_label: date_a,
                            right_label: date_b,
                            swapped: false,
                        }
                    }
                };
                Some(hud::CompareBarMode::Dates {
                    layer_id: comparing.id,
                    is_catalog: true,
                    supports_scalar_diff,
                    supports_cross_fade,
                    mode,
                })
            }
            LayerSummaryKind::Timeline(tl) => {
                let date_a = tl
                    .compare
                    .ref_idx()
                    .and_then(|idx| tl.epochs.get(idx))
                    .map(|e| e.date_label.clone())
                    .unwrap_or(default_a);
                let date_b = tl
                    .epochs
                    .get(tl.active_idx)
                    .map(|e| e.date_label.clone())
                    .unwrap_or(default_b);
                let diff_sign = tl
                    .band_math
                    .as_ref()
                    .map_or(DiffSign::PostMinusPre, |bm| bm.diff_sign);
                let mode = match tl.compare {
                    TimelineCompareMode::CrossFade { blend_t, .. } => hud::CompareDatesMode::Fade {
                        blend_t,
                        date_a,
                        date_b,
                    },
                    TimelineCompareMode::ScalarDiff { .. } => hud::CompareDatesMode::ScalarDiff {
                        diff_sign,
                        colormap: tl.diff_colormap,
                        invert_colormap: tl.diff_invert_colormap,
                    },
                    TimelineCompareMode::EpochSwipe { .. } | TimelineCompareMode::Single => {
                        hud::CompareDatesMode::Swipe {
                            left_label: date_a,
                            right_label: date_b,
                            swapped: false,
                        }
                    }
                };
                Some(hud::CompareBarMode::Dates {
                    layer_id: comparing.id,
                    is_catalog: false,
                    supports_scalar_diff: tl.supports_scalar_diff,
                    supports_cross_fade: tl.supports_cross_fade,
                    mode,
                })
            }
            _ => None,
        }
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
                let mut a_label = "Epoch A".to_owned();
                let mut b_label = "Epoch B".to_owned();
                if let Some(summary) = summaries.iter().find(|s| s.id == layer_id) {
                    match &summary.kind {
                        LayerSummaryKind::Timeline(tl) => {
                            if let Some(ref_idx) = tl.compare.ref_idx()
                                && let Some(ep_a) = tl.epochs.get(ref_idx)
                            {
                                a_label = ep_a.date_label.clone();
                            }
                            if let Some(ep_b) = tl.epochs.get(tl.active_idx) {
                                b_label = ep_b.date_label.clone();
                            }
                        }
                        LayerSummaryKind::CatalogMosaic(cm) => {
                            if let Some(ref d) = cm.epoch_a_date {
                                a_label = d.clone();
                            }
                            b_label = cm.epoch_b_date.clone();
                        }
                        _ => {}
                    }
                }
                let (left_label, right_label) = if swapped {
                    (
                        format!("B (Left): {b_label}"),
                        format!("A (Right): {a_label}"),
                    )
                } else {
                    (
                        format!("A (Left): {a_label}"),
                        format!("B (Right): {b_label}"),
                    )
                };
                hud::SwipeHudMode::IntraLayerEpochs {
                    left_label,
                    right_label,
                }
            }
        }
    }

    pub(super) fn handle_global_input_and_drops(
        &mut self,
        ctx: &egui::Context,
        frame: &eframe::Frame,
    ) -> bool {
        // Advance active quaternion camera flights and smooth exponential zoom
        // easing (cap dt to 50 ms so a frame hitch never jumps abruptly).
        let dt_s = f64::from(ctx.input(|i| i.stable_dt)).clamp(0.0, 0.05);
        self.camera.advance(dt_s);
        let smooth_zoom_moved = self.viewport.advance_smooth_zoom(&mut self.camera, dt_s);

        let close_guard_open = self.close_guard.pending().is_some();
        let other_blocking_modal_open = close_guard_open
            || self.panels.crs_picker.is_open()
            || self.png_export.is_modal_open()
            || self.panels.export_geotiff.open
            || self.panels.settings.is_open();
        let any_blocking_modal_open = other_blocking_modal_open || self.panels.quick_help_open;

        // Keyboard pan (`WASD`/Arrows), zoom (`+`/`-`), heading (`Q`/`E`), and
        // North reset (`N`) when no text field holds focus and no blocking
        // modal is open.
        let mut active = smooth_zoom_moved
            || if any_blocking_modal_open {
                false
            } else {
                self.viewport
                    .handle_keyboard_navigation(ctx, &mut self.camera, dt_s)
            };

        // Global Escape dismissal runs ABOVE `!ctx.egui_wants_keyboard_input()`
        // and above `any_blocking_modal_open` so Escape cancels CloseGuard or
        // dismisses modals/popups/omnibar even while a TextEdit has focus,
        // while yielding first to any active egui ComboBox/menu popup.
        if self.handle_global_escape(ctx) {
            active = true;
        }

        // `Ctrl+K` / `Cmd+K` focuses the Omnibar search well from anywhere
        // unless a blocking modal is open.
        if !any_blocking_modal_open
            && ctx.input_mut(|i| {
                i.consume_key(egui::Modifiers::COMMAND, egui::Key::K)
                    || i.consume_key(egui::Modifiers::CTRL, egui::Key::K)
            })
        {
            self.panels.top_bar.omnibar.request_focus = true;
            active = true;
        }

        // Standard desktop file/window shortcuts (`Ctrl+O`, `Ctrl+S`, `Ctrl+Q`)
        // when no text input, popup menu, or blocking modal owns focus.
        if let Some(shortcut) = desktop_file_shortcut_from_input(ctx, any_blocking_modal_open) {
            match shortcut {
                DesktopFileShortcut::OpenFiles => {
                    self.trigger_native_open_dialog(frame);
                }
                DesktopFileShortcut::Save => {
                    let editing = self.scene.vector_edit().is_active();
                    let target_id = self.scene.vector_edit().target_layer_id();
                    let is_file_backed = target_id.is_some_and(|id| {
                        self.scene
                            .vectors()
                            .layer_meta(id)
                            .is_some_and(|(path, _, _, _)| !path.as_os_str().is_empty())
                    });
                    let in_place_allowed = editing
                        && matches!(
                            self.scene.vector_editor_summary().save_policy,
                            EditSavePolicy::InPlaceAllowed { .. }
                        );
                    let can_persist_inline =
                        target_id.is_some_and(|id| self.scene.vectors().can_persist_inline(id));
                    match resolve_ctrl_s_save_target(
                        editing,
                        target_id,
                        is_file_backed,
                        in_place_allowed,
                        can_persist_inline,
                    ) {
                        CtrlSSaveTarget::ActiveVectorInPlace => {
                            self.save_active_vector_in_place(ctx);
                        }
                        CtrlSSaveTarget::ActiveVectorSaveAs(id) => {
                            self.trigger_save_vector_layer_dialog(
                                id,
                                VectorFormatKind::GeoPackage,
                                frame,
                            );
                        }
                        CtrlSSaveTarget::Project => {
                            self.trigger_save_project_dialog(frame);
                        }
                    }
                }
                DesktopFileShortcut::Quit => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
            active = true;
        }

        if !ctx.egui_wants_keyboard_input() {
            if !other_blocking_modal_open && ctx.input(|i| i.key_pressed(egui::Key::F1)) {
                self.panels.quick_help_open = !self.panels.quick_help_open;
                active = true;
            }
            if !any_blocking_modal_open {
                // Non-conflicting workstation shell shortcuts (preserving WASD/Q/E/N camera nav):
                // 1 Select, 2 Measure, 3 Draw/Edit, 4 Swipe, L Layers, I Inspector, / Omnibar.
                if ctx.input(|i| i.modifiers.is_none() && i.key_pressed(egui::Key::Num1)) {
                    self.set_viewport_tool(ViewportToolMode::Navigate, None);
                    active = true;
                } else if ctx.input(|i| i.modifiers.is_none() && i.key_pressed(egui::Key::Num2)) {
                    self.toggle_measure_tool();
                    active = true;
                } else if ctx.input(|i| i.modifiers.is_none() && i.key_pressed(egui::Key::Num3)) {
                    self.toggle_vector_editor();
                    active = true;
                } else if ctx.input(|i| i.modifiers.is_none() && i.key_pressed(egui::Key::Num4)) {
                    if self.scene.overlays().layer_count() > 0 || self.is_compare_mode_active() {
                        self.toggle_swipe_tool();
                        active = true;
                    }
                } else if ctx.input(|i| i.modifiers.is_none() && i.key_pressed(egui::Key::L)) {
                    self.toggle_layers_panel();
                    active = true;
                } else if ctx.input(|i| i.modifiers.is_none() && i.key_pressed(egui::Key::I)) {
                    if self.panels.inspector.open {
                        self.close_inspector();
                    } else {
                        self.open_inspector();
                    }
                    active = true;
                } else if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Slash))
                {
                    self.panels.top_bar.omnibar.request_focus = true;
                    active = true;
                } else {
                    let timeline_active = should_show_timeline(
                        &self.scene.overlays().layer_summaries_arc(),
                        self.effective_basemap(),
                    );
                    let editing_pre_a = self.scene.scene_clock().comparison().is_some()
                        && self.panels.timeline.compare_focus == CompareDateFocus::PreA;
                    if let Some(step_action) =
                        timeline_step_action_from_input(ctx, timeline_active, editing_pre_a)
                    {
                        active |= self.apply_timeline_actions(vec![step_action]);
                    }
                }
                if self.scene.vector_edit().is_active() {
                    if ctx.input(|i| i.key_pressed(egui::Key::Enter)) {
                        if let Ok(Some(_)) = self
                            .scene
                            .mutate_vector_edit(|ed, vecs| ed.finish_draft(vecs))
                        {
                            self.on_vector_draft_finished();
                        } else {
                            self.panels.vector_editor.invalidate_drafts();
                        }
                        active = true;
                    } else if ctx.input(|i| {
                        i.key_pressed(egui::Key::Delete) || i.key_pressed(egui::Key::Backspace)
                    }) {
                        let summary = self.scene.vector_editor_summary();
                        let mut mutated = false;
                        if summary.can_delete_selected_vertex {
                            mutated = matches!(
                                self.scene
                                    .mutate_vector_edit(|ed, vecs| ed.delete_selected_vertex(vecs)),
                                Ok(true)
                            );
                        } else if summary.selected_row.is_some() {
                            mutated = self
                                .scene
                                .mutate_vector_edit(|ed, vecs| ed.delete_selected_feature(vecs));
                            self.panels.vector_editor.invalidate_drafts();
                        }
                        if mutated {
                            self.persist_if_inline_draft_target();
                        }
                        active = true;
                    } else if ctx.input(|i| {
                        (i.modifiers.ctrl || i.modifiers.command)
                            && !i.modifiers.shift
                            && i.key_pressed(egui::Key::Z)
                    }) {
                        if self.scene.mutate_vector_edit(|ed, vecs| ed.undo(vecs)) {
                            self.persist_if_inline_draft_target();
                        }
                        self.panels.vector_editor.invalidate_drafts();
                        active = true;
                    } else if ctx.input(|i| {
                        (i.modifiers.ctrl || i.modifiers.command)
                            && ((i.modifiers.shift && i.key_pressed(egui::Key::Z))
                                || i.key_pressed(egui::Key::Y))
                    }) {
                        if self.scene.mutate_vector_edit(|ed, vecs| ed.redo(vecs)) {
                            self.persist_if_inline_draft_target();
                        }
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
            stac_dialog_open: true,
            band_math_dialog_open: true,
            feature_properties_open: true,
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
            EscapeDismissTarget::StacDialog,
            EscapeDismissTarget::BandMathDialog,
            EscapeDismissTarget::FeatureProperties,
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
                EscapeDismissTarget::StacDialog => stack.stac_dialog_open = false,
                EscapeDismissTarget::BandMathDialog => stack.band_math_dialog_open = false,
                EscapeDismissTarget::FeatureProperties => stack.feature_properties_open = false,
                EscapeDismissTarget::OmnibarPopup => stack.omnibar_popup_open = false,
                EscapeDismissTarget::ViewportTool => stack.viewport_tool_active = false,
                EscapeDismissTarget::ClickInspect => stack.click_inspect_open = false,
            }
        }
        assert_eq!(resolve_escape_target(stack), None);
    }

    #[test]
    fn escape_cancels_draw_aoi_before_closing_restored_stac_dialog() {
        let mut stac_open = true;
        let mut draw_aoi_active = true;

        // While DrawAoiBox is active, STAC is auto-collapsed so Esc cancels ViewportTool first.
        let snap1 = EscapeStackSnapshot {
            stac_dialog_open: stac_open && !draw_aoi_active,
            viewport_tool_active: draw_aoi_active,
            ..EscapeStackSnapshot::default()
        };
        assert_eq!(
            resolve_escape_target(snap1),
            Some(EscapeDismissTarget::ViewportTool)
        );
        draw_aoi_active = false;

        // Now STAC is restored and the second Esc closes STAC.
        let snap2 = EscapeStackSnapshot {
            stac_dialog_open: stac_open && !draw_aoi_active,
            viewport_tool_active: draw_aoi_active,
            ..EscapeStackSnapshot::default()
        };
        assert_eq!(
            resolve_escape_target(snap2),
            Some(EscapeDismissTarget::StacDialog)
        );
        stac_open = false;
        assert_eq!(
            resolve_escape_target(EscapeStackSnapshot {
                stac_dialog_open: stac_open && !draw_aoi_active,
                viewport_tool_active: draw_aoi_active,
                ..EscapeStackSnapshot::default()
            }),
            None
        );
    }

    #[test]
    fn escape_dismisses_feature_properties_before_exiting_edit_mode() {
        let mut stack = EscapeStackSnapshot {
            feature_properties_open: true,
            viewport_tool_active: true,
            ..EscapeStackSnapshot::default()
        };
        assert_eq!(
            resolve_escape_target(stack),
            Some(EscapeDismissTarget::FeatureProperties),
            "first Escape press must close Feature Properties card without exiting Edit mode"
        );
        stack.feature_properties_open = false;
        assert_eq!(
            resolve_escape_target(stack),
            Some(EscapeDismissTarget::ViewportTool),
            "second Escape press exits the active Edit tool once Feature Properties is closed"
        );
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
                        300.0,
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
    fn escape_on_focused_empty_omnibar_surrenders_focus_without_exiting_viewport_tool() {
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::fonts::build_font_definitions());
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0));
        let mut omnibar = OmnibarUiState::default();
        omnibar.request_focus = true;
        let status = OnlineGeocodeStatus::Idle;

        // Frame 1: focus the empty Omnibar so `omnibar.has_focus == true`, `popup_open == false`.
        let mut out1 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(1.0),
                ..Default::default()
            },
            |ui| {
                egui::Panel::top("test_omnibar_focus").show(ui, |ui| {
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
                        300.0,
                        &mut omnibar,
                        &mut actions,
                    );
                });
            },
        );
        out1.textures_delta.clear();
        assert!(omnibar.has_focus);
        assert!(!omnibar.popup_open);
        assert!(omnibar.query.is_empty());

        // Frame 2: press Escape while Compare/Measure (`viewport_tool_active == true`) is active.
        // Focused empty Omnibar must intercept Escape as `OmnibarPopup` instead of falling through
        // to `ViewportTool`.
        let mut dismissed: Option<EscapeDismissTarget> = None;
        let mut out2 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(1.016),
                events: vec![escape_event()],
                ..Default::default()
            },
            |ui| {
                let stack = EscapeStackSnapshot {
                    omnibar_popup_open: omnibar.popup_open || omnibar.has_focus,
                    viewport_tool_active: true,
                    ..EscapeStackSnapshot::default()
                };
                dismissed = take_global_escape_target(ui.ctx(), stack);
            },
        );
        out2.textures_delta.clear();
        assert_eq!(dismissed, Some(EscapeDismissTarget::OmnibarPopup));
        assert!(
            ctx.memory(|m| m.focused()).is_none(),
            "Escape on focused Omnibar must surrender egui focus"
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
