//! Interactive viewport tool action dispatch (geodesic Measurement, Analytics,
//! unified globe pointer events, and split-screen Swipe HUD) for
//! [`VeldmapApp`].

use eframe::egui;

use crate::layers::{CatalogMosaicEdit, LayerId, OverlayEdit, TimelineEdit};
use crate::measure::{MeasureMode, MeasureSession};
use crate::ui::hud::SwipeHudAction;
use crate::ui::inspector::{AnalyticsUiAction, InspectorAction};
use crate::ui::shell::MeasureAction;
use crate::ui::tools::DataToolKind;
use crate::ui::tools::vector_editor::{UnsavedPromptAction, VectorEditorAction};
use crate::vectors::{
    EditSavePolicy, ProjectedEditHandle, VectorEdit, VectorEditTool, VectorFormatKind,
};

use super::super::VeldmapApp;
use super::super::close_guard::PendingDestructiveAction;
use super::super::viewport_input::{ViewportEvent, ViewportToolMode};

impl VeldmapApp {
    pub(in crate::app) fn apply_measure_action(
        &mut self,
        action: MeasureAction,
        frame: &eframe::Frame,
    ) -> bool {
        match action {
            MeasureAction::SetMode(mode) => {
                self.set_measure_mode(mode);
                true
            }
            MeasureAction::SetUnits(units) => {
                self.scene.mutate_measure(|m| m.set_units(units));
                true
            }
            MeasureAction::Undo => {
                self.scene.mutate_measure(MeasureSession::undo);
                self.panels.measure.clear_notice();
                true
            }
            MeasureAction::Clear => {
                self.scene.mutate_measure(MeasureSession::clear);
                self.panels.measure.clear_notice();
                true
            }
            MeasureAction::Close => {
                self.set_measure_mode(MeasureMode::Off);
                true
            }
            MeasureAction::ExportGeoJson => {
                if let Some(payload) = self.scene.measure().export_geojson_string() {
                    self.trigger_save_geojson_dialog(payload, frame);
                }
                true
            }
            MeasureAction::UseAsStacAoi => {
                if let Some(poly) = self.scene.measure().polygon_geometry() {
                    self.set_viewport_tool(ViewportToolMode::Navigate, None);
                    self.panels.stac.clear_copy_notice();
                    self.scene
                        .mutate_stac(|s| s.set_aoi_geometry(poly, "Measured Area".to_owned()));
                    self.open_data_tool(DataToolKind::StacSearch);
                    self.set_status_notice("Measured polygon set as STAC AOI.".to_owned());
                }
                true
            }
            MeasureAction::UseAsZonalAoi => {
                if let Some(poly) = self.scene.measure().polygon_geometry() {
                    self.scene.mutate_measure(|m| m.clear());
                    self.set_viewport_tool(ViewportToolMode::Navigate, None);
                    let (vec_id, name, _) = self.scene.add_drawn_polygon_aoi(poly);
                    self.persist_session_snapshot(&[]);
                    self.open_analytics_zonal(Some(vec_id));
                    self.set_status_notice(format!("Saved '{name}' for Zonal Stats."));
                }
                true
            }
        }
    }

    pub(in crate::app) fn apply_inspector_actions(
        &mut self,
        actions: Vec<InspectorAction>,
        frame: &eframe::Frame,
    ) -> bool {
        let mut needs_repaint = false;
        let mut analytics_actions = Vec::new();
        let mut layer_actions = Vec::new();

        for action in actions {
            match action {
                InspectorAction::Close => {
                    self.close_inspector();
                    needs_repaint = true;
                }
                InspectorAction::Analytics(act) => analytics_actions.push(act),
                InspectorAction::Layer(act) => layer_actions.push(*act),
                InspectorAction::Workspace(cmd) => {
                    needs_repaint |= self.apply_workspace_command(cmd, frame);
                }
                InspectorAction::SelectFeature(fref) => {
                    needs_repaint |= self.scene.select_feature(fref);
                }
                InspectorAction::ZoomToFeature(fref) => {
                    needs_repaint |= self.scene.select_feature(Some(fref));
                    if let Some(bounds) = self.scene.vector_feature_bounds(fref) {
                        self.focus_footprint(bounds);
                        needs_repaint = true;
                    }
                }
                InspectorAction::ChoroplethChanged => {
                    needs_repaint |= self.sync_analytics_choropleth();
                }
            }
        }

        needs_repaint |= dispatch_inspector_action_batches(
            self,
            layer_actions,
            analytics_actions,
            |app, acts| app.apply_layer_actions(acts, frame),
            |app, acts| app.apply_analytics_actions(acts, frame),
        );
        needs_repaint
    }

    fn apply_analytics_actions(
        &mut self,
        actions: Vec<AnalyticsUiAction>,
        frame: &eframe::Frame,
    ) -> bool {
        let mut needs_repaint = false;
        for action in actions {
            match action {
                AnalyticsUiAction::ModeChanged => {
                    self.set_pixel_pick_armed(false);
                    needs_repaint |= self.scene.mutate_analytics(|a| a.clear_highlight());
                }
                AnalyticsUiAction::SetPickPoint(armed) => {
                    self.set_pixel_pick_armed(armed);
                    needs_repaint = true;
                }
                AnalyticsUiAction::RunZonal {
                    layer_id,
                    vector_layer_id,
                    weighting,
                    metric,
                    temporal_scope,
                    series_range,
                    secondary,
                } => {
                    if let Err(err) = self.scene.start_zonal_analytics(
                        layer_id,
                        vector_layer_id,
                        weighting,
                        metric,
                        temporal_scope,
                        series_range,
                        secondary,
                    ) {
                        self.set_status_notice(err);
                    }
                    needs_repaint = true;
                }
                AnalyticsUiAction::RunPixel {
                    layer_id,
                    metric,
                    series_range,
                } => {
                    if let Some(pt) = self.scene.analytics().picked_point()
                        && let Err(err) =
                            self.scene
                                .start_pixel_analytics(layer_id, pt, metric, series_range)
                    {
                        self.set_status_notice(err);
                    }
                    needs_repaint = true;
                }
                AnalyticsUiAction::Cancel => {
                    self.scene.mutate_analytics(|a| a.cancel_active());
                    needs_repaint = true;
                }
                AnalyticsUiAction::Workspace(cmd) => {
                    needs_repaint |= self.apply_workspace_command(cmd, frame);
                }
                AnalyticsUiAction::ExportCsv => {
                    if let Some((default_name, payload)) = self.scene.analytics().export_csv() {
                        self.trigger_save_csv_dialog(&default_name, payload, frame);
                    }
                    needs_repaint = true;
                }
                AnalyticsUiAction::HoverPolygon(idx) => {
                    needs_repaint |= self.scene.mutate_analytics(|a| a.set_hovered_polygon(idx));
                }
                AnalyticsUiAction::SelectPolygon(idx) => {
                    let feature_ref = idx
                        .and_then(|poly_idx| self.scene.analytics().feature_for_polygon(poly_idx));
                    needs_repaint |= self.scene.select_feature(feature_ref);
                }
            }
        }
        needs_repaint
    }

    pub(in crate::app) fn apply_viewport_event(
        &mut self,
        ctx: &egui::Context,
        ev: ViewportEvent,
        edit_handles: &[ProjectedEditHandle],
    ) -> bool {
        match ev {
            ViewportEvent::MeasurePoint(clicked_pt) => {
                self.scene.mutate_measure(|m| m.add_point(clicked_pt));
                self.panels.measure.clear_notice();
                true
            }
            ViewportEvent::EditVectorClick { point, screen_pos } => {
                let tol_m = self.click_hit_tolerance_m(ctx);
                let changed = self.scene.mutate_vector_edit(|ed, vecs| {
                    ed.handle_map_click(
                        point,
                        [screen_pos.x, screen_pos.y],
                        tol_m,
                        edit_handles,
                        vecs,
                    )
                });
                if changed {
                    self.panels.vector_editor.invalidate_drafts();
                    self.persist_if_inline_draft_target();
                }
                changed
            }
            ViewportEvent::EditVectorFinishDraft { final_point } => {
                let res = self
                    .scene
                    .mutate_vector_edit(|ed, vecs| ed.finish_draft_with_point(final_point, vecs));
                match res {
                    Ok(Some(_)) => {
                        self.on_vector_draft_finished();
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        self.scene.mutate_vector_edit(|ed, _| ed.set_notice(err));
                        true
                    }
                }
            }
            ViewportEvent::EditVertexDrag {
                vertex_index,
                point,
                started,
                finished,
            } => {
                let changed = self.scene.mutate_vector_edit(|ed, vecs| {
                    if started || !ed.is_dragging_vertex() {
                        let _ = ed.begin_vertex_drag(vertex_index, vecs);
                    }
                    let mut dirty = ed.update_vertex_drag(point, vecs);
                    if finished {
                        dirty |= ed.finish_vertex_drag(vecs);
                    }
                    dirty
                });
                if finished {
                    self.panels.vector_editor.invalidate_drafts();
                    self.persist_if_inline_draft_target();
                }
                changed
            }
            ViewportEvent::EditVertexDragCancelled => {
                self.scene
                    .mutate_vector_edit(|ed, vecs| ed.cancel_vertex_drag(vecs));
                true
            }
            ViewportEvent::MapClick {
                point: clicked_pt,
                screen_pos,
                explicit_inspect,
            } => {
                if self.is_pixel_pick_armed() {
                    self.set_pixel_pick_armed(false);
                    if let Some(layer_id) = self.panels.inspector.analytics.selected_layer {
                        self.open_analytics_pixel(layer_id, clicked_pt);
                    }
                    return true;
                }
                // Plain single-click on bare basemap with zero raster/vector hits
                // dismisses any open Point Readout without spawning an empty
                // popover; clicking any visible raster/vector layer OR holding
                // `Alt+Click` (`explicit_inspect`) opens Point Readout cleanly.
                let tol_m = self.click_hit_tolerance_m(ctx);
                let swipe_filter = self.swipe_cursor_filter_at(ctx, screen_pos);
                let opened = self.scene.start_click_inspect_if_hit(
                    clicked_pt,
                    tol_m,
                    swipe_filter,
                    explicit_inspect,
                );
                self.click_inspect_anchor = opened.then_some(screen_pos);
                if opened && let Some(sel) = self.scene.selected_feature() {
                    self.panels.inspector.table_vector_id = Some(sel.layer_id);
                }
                true
            }
            ViewportEvent::DoubleClickZoom => {
                self.scene.clear_click_inspect();
                self.click_inspect_anchor = None;
                true
            }
            ViewportEvent::AoiBox { bbox, finished } => {
                if finished {
                    self.scene
                        .mutate_stac(|s| s.set_aoi_bbox(bbox, "Drawn Box".to_owned()));
                    self.set_viewport_tool(ViewportToolMode::Navigate, None);
                } else {
                    self.scene.mutate_stac(|s| s.set_aoi_preview_bbox(bbox));
                }
                true
            }
            ViewportEvent::AoiBoxCancelled => {
                self.set_viewport_tool(ViewportToolMode::Navigate, None);
                true
            }
            ViewportEvent::SwipeSplitT { split_t, finished } => {
                self.restore_tracker.clear_pending_swipe();
                self.swipe.set_split_t(split_t);
                if finished {
                    self.persist_session_snapshot(&[]);
                }
                true
            }
        }
    }

    pub(in crate::app) fn persist_if_inline_draft_target(&mut self) {
        if let Some(layer_id) = self.scene.vector_edit().target_layer_id()
            && self
                .scene
                .vectors()
                .layer_meta(layer_id)
                .is_some_and(|(path, fmt, _, _)| {
                    fmt == VectorFormatKind::DrawnAoi && path.as_os_str().is_empty()
                })
        {
            self.persist_session_snapshot(&[]);
        }
    }

    /// Sync Inspector AOI & Table layer pickers right after finishing a drawn
    /// vector feature so newly drawn AOI polygons are immediately selectable
    /// for Zonal Analytics without manual re-selection, and persist inline
    /// `DrawnAoi` drafts immediately into `session.json`.
    pub(in crate::app) fn on_vector_draft_finished(&mut self) {
        self.panels.vector_editor.invalidate_drafts();
        if let Some(layer_id) = self.scene.vector_edit().target_layer_id() {
            self.panels.inspector.table_vector_id = Some(layer_id);
            if self
                .scene
                .vectors()
                .polygon_aoi_options()
                .iter()
                .any(|a| a.id == layer_id)
            {
                self.panels.inspector.analytics.selected_vector_id = Some(layer_id);
            }
        }
        self.persist_if_inline_draft_target();
    }

    fn set_swipe_side(&mut self, is_left: bool, id: Option<LayerId>) -> bool {
        self.restore_tracker.clear_pending_swipe();
        let mut changed = if is_left {
            self.swipe.set_left_layer(id)
        } else {
            self.swipe.set_right_layer(id)
        };
        if let Some(lid) = id {
            changed |= self.scene.edit_overlay(lid, OverlayEdit::SetVisible(true));
        }
        if changed {
            self.persist_session_snapshot(&[]);
        }
        changed
    }

    pub(in crate::app) fn apply_swipe_action(&mut self, act: SwipeHudAction) -> bool {
        match act {
            SwipeHudAction::SetLeft(id) => self.set_swipe_side(true, id),
            SwipeHudAction::SetRight(id) => self.set_swipe_side(false, id),
            SwipeHudAction::SwitchToBetweenLayers => {
                // Preserve pinned A/B dates while temporarily viewing Layers Swipe
                // so flipping back to Dates restores the user's exact dates.
                super::timeline::suspend_compare_dates(
                    &mut self.scene,
                    &mut self.suspended_compare_dates,
                );
                let entries = self.scene.overlays().layer_list_entries();
                if !entries.is_empty() {
                    self.restore_tracker.clear_pending_swipe();
                    self.swipe.activate(&entries);
                    self.persist_session_snapshot(&[]);
                }
                true
            }
            SwipeHudAction::SwitchToIntraLayerEpochs(layer_id) => {
                let changed = self.activate_temporal_epoch_swipe(layer_id);
                if changed {
                    self.persist_session_snapshot(&[]);
                }
                changed
            }
            SwipeHudAction::SetDatesMode { layer_id, choice } => {
                let changed = self.set_dates_compare_mode(layer_id, choice);
                if changed {
                    self.persist_session_snapshot(&[]);
                }
                changed
            }
            SwipeHudAction::SetCrossFadeBlend {
                layer_id,
                is_catalog,
                blend_t,
                commit,
            } => {
                let edit = if is_catalog {
                    OverlayEdit::CatalogMosaic(CatalogMosaicEdit::SetBlendT(blend_t))
                } else {
                    OverlayEdit::Timeline(TimelineEdit::SetBlendT(blend_t))
                };
                let changed = self.scene.edit_overlay(layer_id, edit);
                if commit {
                    self.persist_session_snapshot(&[]);
                }
                changed || commit
            }
            SwipeHudAction::SetDiffColormap {
                layer_id,
                is_catalog,
                colormap,
                invert,
            } => {
                let edit = if is_catalog {
                    OverlayEdit::CatalogMosaic(CatalogMosaicEdit::SetDiffColormap {
                        colormap,
                        invert,
                    })
                } else {
                    OverlayEdit::Timeline(TimelineEdit::SetDiffColormap { colormap, invert })
                };
                let changed = self.scene.edit_overlay(layer_id, edit);
                if changed {
                    self.persist_session_snapshot(&[]);
                }
                changed
            }
            SwipeHudAction::Swap => {
                self.restore_tracker.clear_pending_swipe();
                self.swipe.swap_sides();
                self.persist_session_snapshot(&[]);
                true
            }
            SwipeHudAction::Close => {
                let _ = self.exit_compare_mode();
                true
            }
        }
    }

    pub(in crate::app) fn apply_vector_editor_actions(
        &mut self,
        ctx: &egui::Context,
        actions: Vec<VectorEditorAction>,
        frame: &eframe::Frame,
    ) -> bool {
        let mut needs_repaint = false;
        for action in actions {
            match action {
                VectorEditorAction::Workspace(cmd) => {
                    needs_repaint |= self.apply_workspace_command(cmd, frame);
                }
                VectorEditorAction::StartNewLayer => {
                    self.create_and_edit_vector_layer(VectorEditTool::DrawPolygon);
                    needs_repaint = true;
                }
                VectorEditorAction::StartEditingLayer(id) => {
                    self.start_editing_vector_layer(id, VectorEditTool::SelectAndEdit);
                    needs_repaint = true;
                }
                VectorEditorAction::StopEditing => {
                    self.set_viewport_tool(ViewportToolMode::Navigate, None);
                    needs_repaint = true;
                }
                VectorEditorAction::SetTool(tool) => {
                    self.scene
                        .mutate_vector_edit(|ed, vecs| ed.set_tool(tool, vecs));
                    self.viewport.cancel_edit_drag();
                    needs_repaint = true;
                }
                VectorEditorAction::FinishDraft => {
                    let res = self
                        .scene
                        .mutate_vector_edit(|ed, vecs| ed.finish_draft(vecs));
                    match res {
                        Ok(Some(_)) => {
                            self.on_vector_draft_finished();
                        }
                        Ok(None) => {}
                        Err(err) => {
                            self.scene.mutate_vector_edit(|ed, _| ed.set_notice(err));
                        }
                    }
                    needs_repaint = true;
                }
                VectorEditorAction::CancelDraft => {
                    self.scene
                        .mutate_vector_edit(|ed, vecs| ed.cancel_draft(vecs));
                    needs_repaint = true;
                }
                VectorEditorAction::DeleteSelectedFeature => {
                    let _ = self
                        .scene
                        .mutate_vector_edit(|ed, vecs| ed.delete_selected_feature(vecs));
                    self.panels.vector_editor.invalidate_drafts();
                    self.persist_if_inline_draft_target();
                    needs_repaint = true;
                }
                VectorEditorAction::DeleteSelectedVertex => {
                    if let Err(err) = self
                        .scene
                        .mutate_vector_edit(|ed, vecs| ed.delete_selected_vertex(vecs))
                    {
                        self.scene.mutate_vector_edit(|ed, _| ed.set_notice(err));
                    } else {
                        self.persist_if_inline_draft_target();
                    }
                    needs_repaint = true;
                }
                VectorEditorAction::Undo => {
                    let _ = self.scene.mutate_vector_edit(|ed, vecs| ed.undo(vecs));
                    self.panels.vector_editor.invalidate_drafts();
                    self.persist_if_inline_draft_target();
                    needs_repaint = true;
                }
                VectorEditorAction::Redo => {
                    let _ = self.scene.mutate_vector_edit(|ed, vecs| ed.redo(vecs));
                    self.panels.vector_editor.invalidate_drafts();
                    self.persist_if_inline_draft_target();
                    needs_repaint = true;
                }
                VectorEditorAction::SetFeatureName(name) => {
                    let _ = self
                        .scene
                        .mutate_vector_edit(|ed, vecs| ed.set_selected_feature_name(name, vecs));
                    self.panels.vector_editor.invalidate_drafts();
                    self.persist_if_inline_draft_target();
                    needs_repaint = true;
                }
                VectorEditorAction::SetAttribute { column, value } => {
                    if let Err(err) = self.scene.mutate_vector_edit(|ed, vecs| {
                        ed.set_selected_attribute(&column, value, vecs)
                    }) {
                        self.scene.mutate_vector_edit(|ed, _| ed.set_notice(err));
                    } else {
                        self.persist_if_inline_draft_target();
                    }
                    self.panels.vector_editor.invalidate_drafts();
                    needs_repaint = true;
                }
                VectorEditorAction::AddColumn { name, data_type } => {
                    if let Err(err) = self
                        .scene
                        .mutate_vector_edit(|ed, vecs| ed.add_column(name, data_type, vecs))
                    {
                        self.scene.mutate_vector_edit(|ed, _| ed.set_notice(err));
                    } else {
                        self.persist_if_inline_draft_target();
                    }
                    self.panels.vector_editor.invalidate_drafts();
                    needs_repaint = true;
                }
                VectorEditorAction::SaveInPlace => {
                    self.save_active_vector_in_place(ctx);
                    needs_repaint = true;
                }
                VectorEditorAction::SaveAsGeoPackage => {
                    if let Some(id) = self.scene.vector_edit().target_layer_id() {
                        self.trigger_save_vector_layer_dialog(
                            id,
                            VectorFormatKind::GeoPackage,
                            frame,
                        );
                        needs_repaint = true;
                    }
                }
                VectorEditorAction::SaveAsGeoJson => {
                    if let Some(id) = self.scene.vector_edit().target_layer_id() {
                        self.trigger_save_vector_layer_dialog(id, VectorFormatKind::GeoJson, frame);
                        needs_repaint = true;
                    }
                }
            }
        }
        needs_repaint
    }

    pub(in crate::app) fn apply_unsaved_prompt_action(
        &mut self,
        ctx: &egui::Context,
        action: UnsavedPromptAction,
        frame: &eframe::Frame,
    ) -> bool {
        match action {
            UnsavedPromptAction::Cancel => {
                self.close_guard.cancel();
                true
            }
            UnsavedPromptAction::Discard => {
                if let Some(pending) = self.close_guard.confirm_discard() {
                    self.execute_pending_destructive_action(ctx, pending);
                }
                true
            }
            UnsavedPromptAction::Save => {
                let target_id = match self.close_guard.pending() {
                    Some(PendingDestructiveAction::RemoveVectorLayer { id }) => Some(*id),
                    Some(
                        PendingDestructiveAction::NewWorkspace
                        | PendingDestructiveAction::CloseApp
                        | PendingDestructiveAction::ApplyProject { .. },
                    ) => self.scene.vectors().first_unpersisted_vector_id(),
                    None => None,
                };
                let Some(id) = target_id else {
                    self.close_guard.cancel();
                    return true;
                };
                self.close_guard.mark_resume_after_save();
                self.start_editing_vector_layer(id, VectorEditTool::SelectAndEdit);
                let summary = self.scene.vector_editor_summary();
                if matches!(summary.save_policy, EditSavePolicy::InPlaceAllowed { .. }) {
                    self.save_active_vector_in_place(ctx);
                } else {
                    self.trigger_save_vector_layer_dialog(id, VectorFormatKind::GeoPackage, frame);
                }
                true
            }
        }
    }

    pub(in crate::app) fn maybe_resume_guarded_action_after_save(&mut self, ctx: &egui::Context) {
        let still_dirty = match self.close_guard.pending() {
            Some(PendingDestructiveAction::RemoveVectorLayer { id }) => {
                self.scene.vectors().is_layer_dirty(*id)
            }
            Some(
                PendingDestructiveAction::NewWorkspace
                | PendingDestructiveAction::CloseApp
                | PendingDestructiveAction::ApplyProject { .. },
            ) => self.scene.vectors().has_unpersisted_vector_edits(),
            None => false,
        };
        if let Some(action) = self.close_guard.take_resumed_after_save(still_dirty) {
            self.execute_pending_destructive_action(ctx, action);
        }
    }

    fn execute_pending_destructive_action(
        &mut self,
        ctx: &egui::Context,
        action: PendingDestructiveAction,
    ) {
        match action {
            PendingDestructiveAction::CloseApp => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            PendingDestructiveAction::NewWorkspace => {
                self.reset_to_new_workspace_now();
            }
            PendingDestructiveAction::ApplyProject {
                project,
                source_path,
            } => {
                self.apply_loaded_project_now(*project, &source_path);
            }
            PendingDestructiveAction::RemoveVectorLayer { id } => {
                let is_persisted = self.scene.vectors().is_persisted(id);
                let changed = self.scene.edit_vector(id, VectorEdit::Remove);
                if changed && is_persisted {
                    self.persist_session_snapshot(&[]);
                }
            }
        }
    }

    /// Compute the ground hit-test tolerance in metres (~8 logical px at the
    /// active viewport height, clamped to `[1 m, 50 km]`) shared by Click-to-Inspect
    /// and Boundary Editor clicks.
    fn click_hit_tolerance_m(&self, ctx: &egui::Context) -> f64 {
        let ppp = super::super::clamped_ppp(ctx);
        let vp_h_pt = self
            .viewport
            .viewport_rect()
            .map_or(self.viewport.viewport_height_px() / f64::from(ppp), |r| {
                f64::from(r.height())
            })
            .max(1.0);
        (self.camera.metres_per_pixel(vp_h_pt) * 8.0).clamp(1.0, 50_000.0)
    }

    /// Persist the active Boundary Editor layer in place, updating session
    /// state and resuming (or clearing on error) any guarded close/switch flow.
    pub(in crate::app) fn save_active_vector_in_place(&mut self, ctx: &egui::Context) {
        let res = self
            .scene
            .mutate_vector_edit(|ed, vecs| ed.save_in_place(vecs));
        match res {
            Ok(path) => {
                self.persist_session_snapshot(std::slice::from_ref(&path));
                self.set_status_notice(format!(
                    "Saved {}",
                    crate::format::display_name_from_path(&path)
                ));
                self.maybe_resume_guarded_action_after_save(ctx);
            }
            Err(err) => {
                self.close_guard.clear_resume_after_save();
                self.scene
                    .mutate_vector_edit(|ed, _| ed.set_notice(err.clone()));
                self.set_status_notice(err);
            }
        }
    }
}

/// Ordered batch dispatch for split Inspector actions: layer edits (such as
/// switching a True Color layer to an analytical NDVI lens via `Plot NDVI`)
/// must execute before analytics actions (such as `RunPixel`) so the newly
/// selected lens is active before analytics snapshots the layer.
fn dispatch_inspector_action_batches<Ctx, FL, FA>(
    ctx: &mut Ctx,
    layer_actions: Vec<crate::ui::layers::LayerUiAction>,
    analytics_actions: Vec<AnalyticsUiAction>,
    mut apply_layers: FL,
    mut apply_analytics: FA,
) -> bool
where
    FL: FnMut(&mut Ctx, Vec<crate::ui::layers::LayerUiAction>) -> bool,
    FA: FnMut(&mut Ctx, Vec<AnalyticsUiAction>) -> bool,
{
    let mut needs_repaint = false;
    if !layer_actions.is_empty() {
        needs_repaint |= apply_layers(ctx, layer_actions);
    }
    if !analytics_actions.is_empty() {
        needs_repaint |= apply_analytics(ctx, analytics_actions);
    }
    needs_repaint
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analytics::AnalyticsMetric;
    use crate::layers::CatalogMosaicLens;
    use crate::ui::layers::{EditPersist, LayerUiAction};

    #[test]
    fn inspector_action_batches_apply_layer_lens_switch_before_run_pixel() {
        let layer_id = LayerId::from_raw_for_test(42);
        let layer_actions = vec![LayerUiAction::EditRaster {
            id: layer_id,
            edit: OverlayEdit::CatalogMosaic(CatalogMosaicEdit::SetLens(
                CatalogMosaicLens::analytical("ndvi"),
            )),
            persist: EditPersist::OnChange,
        }];
        let analytics_actions = vec![AnalyticsUiAction::RunPixel {
            layer_id,
            metric: AnalyticsMetric::Default,
            series_range: crate::analytics::SeriesRangePreset::Days90,
        }];

        struct MockApp {
            active_lens: CatalogMosaicLens,
            observed_lens_during_pixel_run: Option<CatalogMosaicLens>,
            order: Vec<&'static str>,
        }

        let mut app = MockApp {
            active_lens: CatalogMosaicLens::TrueColor,
            observed_lens_during_pixel_run: None,
            order: Vec::new(),
        };

        let repaint = dispatch_inspector_action_batches(
            &mut app,
            layer_actions,
            analytics_actions,
            |app, acts| {
                app.order.push("layer");
                for act in acts {
                    if let LayerUiAction::EditRaster {
                        id,
                        edit: OverlayEdit::CatalogMosaic(CatalogMosaicEdit::SetLens(lens)),
                        ..
                    } = act
                    {
                        assert_eq!(id, layer_id);
                        app.active_lens = lens;
                    }
                }
                true
            },
            |app, acts| {
                app.order.push("analytics");
                assert_eq!(acts.len(), 1);
                app.observed_lens_during_pixel_run = Some(app.active_lens.clone());
                true
            },
        );

        assert!(repaint);
        assert_eq!(app.order, vec!["layer", "analytics"]);
        assert_eq!(
            app.observed_lens_during_pixel_run,
            Some(CatalogMosaicLens::analytical("ndvi")),
            "Plot NDVI must switch the layer lens to NDVI before RunPixel snapshots it"
        );
    }
}
