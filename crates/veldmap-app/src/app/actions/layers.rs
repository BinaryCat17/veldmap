//! Layer list, Cloud/STAC discovery & AOI, and CRS picker action dispatch for
//! [`VeldmapApp`].

use eframe::egui;

use crate::analytics::AnalyticsMode;
use crate::layers::{DemMosaicOpenRequest, OverlayEdit, TimelineEdit};
use crate::stac::StacSession;
use crate::ui::crs_picker::CrsPickerAction;
use crate::ui::eo_tools::EoToolKind;
use crate::ui::layers::{EditPersist, LayerUiAction};
use crate::ui::settings::SettingsTab;
use crate::ui::stac::StacUiAction;
use crate::vectors::{VectorEdit, VectorEditTool, VectorLayerId};

use super::super::VeldmapApp;
use super::super::close_guard::PendingDestructiveAction;
use super::super::viewport_input::ViewportToolMode;

impl VeldmapApp {
    pub(in crate::app) fn apply_layer_actions(
        &mut self,
        actions: Vec<LayerUiAction>,
        frame: &eframe::Frame,
    ) -> bool {
        let mut needs_repaint = false;
        let mut session_dirty = false;
        for action in actions {
            match action {
                LayerUiAction::OpenFileDialog => {
                    self.trigger_native_open_dialog(frame);
                    needs_repaint = true;
                }
                LayerUiAction::OpenTimelineFolderDialog => {
                    self.trigger_open_timeline_folder_dialog(frame);
                    needs_repaint = true;
                }
                LayerUiAction::OpenPath(path) => {
                    self.open_user_paths(vec![path], None);
                    needs_repaint = true;
                }
                LayerUiAction::RetryUnavailableSessionLayers => {
                    self.retry_unavailable_session_layers();
                    needs_repaint = true;
                }
                LayerUiAction::HideUnavailableSessionNotice => {
                    self.restore_tracker.hide_notices();
                    needs_repaint = true;
                }
                LayerUiAction::ForgetUnavailableSessionLayers => {
                    if self.restore_tracker.forget_unavailable() {
                        session_dirty = true;
                    }
                    needs_repaint = true;
                }
                LayerUiAction::EditRaster { id, edit, persist } => {
                    let exists = self.scene.overlays().has_layer(id);
                    let is_timeline_scrub = matches!(
                        edit,
                        OverlayEdit::Timeline(
                            TimelineEdit::SetActiveEpoch(_) | TimelineEdit::StepEpoch(_)
                        )
                    );
                    let compare_swipe_intent = match edit {
                        OverlayEdit::Timeline(TimelineEdit::SetCompareMode(mode)) => Some(
                            matches!(mode, crate::layers::TimelineCompareMode::EpochSwipe { .. }),
                        ),
                        OverlayEdit::CatalogMosaic(
                            crate::layers::CatalogMosaicEdit::SetCompareMode(mode),
                        ) => Some(matches!(
                            mode,
                            crate::layers::CatalogMosaicCompareMode::EpochSwipe
                        )),
                        _ => None,
                    };
                    let changed = self.scene.edit_overlay(id, edit);
                    if let Some(wants_swipe) = compare_swipe_intent {
                        if wants_swipe {
                            if changed {
                                self.activate_intra_layer_swipe(id);
                                needs_repaint = true;
                            }
                        } else if self.swipe.intra_layer_id() == Some(id) {
                            self.set_viewport_tool(ViewportToolMode::Navigate, None);
                            needs_repaint = true;
                        }
                    }
                    if changed && is_timeline_scrub && self.scene.sync_clock_from_timeline(id) {
                        self.sync_gibs_date_from_clock();
                    }
                    needs_repaint |= changed;
                    if exists {
                        session_dirty |= match persist {
                            EditPersist::OnChange => changed,
                            EditPersist::OnCommit(commit) => commit,
                        };
                    }
                }
                LayerUiAction::SetStream(id, spec) => {
                    let exists = self.scene.overlays().has_layer(id);
                    match self.scene.set_overlay_stream(id, spec) {
                        Ok(changed) => {
                            needs_repaint |= changed;
                            if exists {
                                session_dirty |= changed;
                            }
                        }
                        Err(err) => {
                            self.panels.layers.push_error(err);
                            needs_repaint = true;
                        }
                    }
                }
                LayerUiAction::OpenCrsPicker(id, name) => {
                    let existing = self.scene.overlays().layer_crs_override(id);
                    self.panels.crs_picker.open_for_layer(id, name, existing);
                    needs_repaint = true;
                }
                LayerUiAction::OpenCrsPickerForPendingPath(path) => {
                    self.panels.crs_picker.open_for_pending_path(path);
                    needs_repaint = true;
                }
                LayerUiAction::ZoomToExtent(bounds) => {
                    self.focus_footprint(bounds);
                    needs_repaint = true;
                }
                LayerUiAction::ReloadBypassCache(id) => {
                    if let Err(err) = self.scene.begin_reload_overlay_bypass_cache(id) {
                        tracing::warn!(?id, error = %err, "Failed to queue overlay reload");
                        self.panels.layers.push_error(err);
                    }
                    needs_repaint = true;
                }
                LayerUiAction::OpenExportGeoTiff(id) => {
                    if self.scene.geotiff_export().progress().is_some() {
                        self.panels.export_geotiff.open = true;
                    } else {
                        let aois = self.scene.vectors().polygon_aoi_options();
                        self.scene.clear_geotiff_export_outcome();
                        self.panels.export_geotiff.open_for_layer(Some(id), &aois);
                    }
                    needs_repaint = true;
                }
                LayerUiAction::EditVector { id, edit, persist } => {
                    if matches!(edit, VectorEdit::Remove) {
                        let is_dirty = self.scene.vectors().is_layer_dirty(id);
                        if self
                            .close_guard
                            .request_action(
                                PendingDestructiveAction::RemoveVectorLayer { id },
                                is_dirty,
                            )
                            .is_none()
                        {
                            needs_repaint = true;
                            continue;
                        }
                    }
                    let is_persisted = self.scene.vectors().is_persisted(id);
                    let changed = self.scene.edit_vector(id, edit);
                    needs_repaint |= changed;
                    if is_persisted {
                        session_dirty |= match persist {
                            EditPersist::OnChange => changed,
                            EditPersist::OnCommit(commit) => commit,
                        };
                    }
                }
                LayerUiAction::EditVectorLayer(id) => {
                    self.start_editing_vector_layer(id, VectorEditTool::SelectAndEdit);
                    needs_repaint = true;
                }
                LayerUiAction::UseVectorAsStacAoi(id) => {
                    self.use_vector_as_stac_aoi(id);
                    self.open_eo_tool(EoToolKind::StacBrowser);
                    needs_repaint = true;
                }
                LayerUiAction::AnalyzeVectorAoi(id) => {
                    self.panels.context_drawer.open = true;
                    self.panels.context_drawer.tab =
                        crate::ui::context_drawer::ContextDrawerTab::Analytics;
                    self.panels.context_drawer.analytics.mode = AnalyticsMode::ZonalAoi;
                    self.panels.context_drawer.analytics.selected_vector_id = Some(id);
                    needs_repaint = true;
                }
                LayerUiAction::DrawPolygonAoi => {
                    self.create_and_edit_vector_layer(VectorEditTool::DrawPolygon);
                    needs_repaint = true;
                }
                LayerUiAction::CreateBandMath(spec) => {
                    match self.scene.create_band_math_from_loaded(spec) {
                        Ok((_id, bounds)) => {
                            self.panels.layers.on_band_math_created();
                            if let Some(b) = bounds {
                                self.focus_footprint(b);
                            }
                            session_dirty = true;
                        }
                        Err(err) => {
                            self.panels.layers.push_error(err);
                        }
                    }
                    needs_repaint = true;
                }
                LayerUiAction::EditXyzOverlay { id, edit, persist } => {
                    let changed = self.scene.edit_xyz_overlay(id, edit);
                    needs_repaint |= changed;
                    session_dirty |= match persist {
                        EditPersist::OnChange => changed,
                        EditPersist::OnCommit(commit) => commit,
                    };
                }
                LayerUiAction::AddXyzOverlayFromProfile(profile_name) => {
                    let xyz_settings = self.storage.settings().xyz.clone();
                    if let Some(profile) = xyz_settings.profile_by_name(&profile_name) {
                        self.scene.add_xyz_overlay(
                            crate::basemap::XyzOverlayOpenSpec::from_profile(profile),
                            &xyz_settings,
                        );
                        session_dirty = true;
                        needs_repaint = true;
                    }
                }
                LayerUiAction::OpenXyzOverlaySettings => {
                    self.open_settings_tab(SettingsTab::Basemap);
                    needs_repaint = true;
                }
            }
        }
        if session_dirty {
            self.persist_session_snapshot(false, &[]);
        }
        needs_repaint
    }

    fn use_vector_as_stac_aoi(&mut self, id: VectorLayerId) {
        if let Some((geom, poly_count)) = self.scene.vectors().combined_polygon_geometry(id) {
            let base_label = self
                .scene
                .vectors()
                .layer_name(id)
                .map_or_else(|| "GeoJSON AOI".to_owned(), str::to_owned);
            let label = if poly_count > 1 {
                format!("{base_label} ({poly_count} polygons)")
            } else {
                base_label.clone()
            };
            self.deactivate_draw_aoi();
            self.panels.stac.clear_copy_notice();
            self.scene.mutate_stac(|s| s.set_aoi_geometry(geom, label));
            if poly_count > 1 {
                self.set_status_notice(format!(
                    "STAC AOI set from '{base_label}' ({poly_count} polygons combined)."
                ));
            }
        }
    }

    pub(in crate::app) fn apply_stac_actions(
        &mut self,
        actions: Vec<StacUiAction>,
        ctx: &egui::Context,
    ) -> bool {
        let mut needs_repaint = false;
        for action in actions {
            match action {
                StacUiAction::Search(request) => {
                    let stac_settings = &self.storage.settings().stac;
                    let res = self
                        .scene
                        .mutate_stac(|s| s.begin_search(&request, stac_settings));
                    if let Err(err) = res {
                        self.scene.mutate_stac(|s| s.set_error(err));
                    }
                    needs_repaint = true;
                }
                StacUiAction::LoadMore => {
                    let res = self.scene.mutate_stac(StacSession::begin_load_more);
                    if let Err(err) = res {
                        self.scene.mutate_stac(|s| s.set_error(err));
                    }
                    needs_repaint = true;
                }
                StacUiAction::CancelSearch => {
                    self.scene.mutate_stac(StacSession::cancel);
                    needs_repaint = true;
                }
                StacUiAction::ClearResults => {
                    self.scene.mutate_stac(StacSession::clear_results);
                    needs_repaint = true;
                }
                StacUiAction::DismissError => {
                    self.scene.mutate_stac(StacSession::clear_error);
                    needs_repaint = true;
                }
                StacUiAction::CaptureViewportAoi => {
                    if let Some(bbox) = self.viewport.viewport_bbox(&self.camera) {
                        self.deactivate_draw_aoi();
                        self.scene
                            .mutate_stac(|s| s.set_aoi_bbox(bbox, "Viewport".to_owned()));
                    } else {
                        self.scene.mutate_stac(|s| {
                            s.set_error(
                                "Zoom onto the globe before capturing Viewport AOI.".to_owned(),
                            );
                        });
                    }
                    needs_repaint = true;
                }
                StacUiAction::ToggleDrawAoiBox => {
                    self.set_draw_aoi_active(!self.panels.draw_aoi_active);
                    needs_repaint = true;
                }
                StacUiAction::UseVectorAoi(id) => {
                    self.use_vector_as_stac_aoi(id);
                    needs_repaint = true;
                }
                StacUiAction::ClearAoi => {
                    self.deactivate_draw_aoi();
                    self.scene.mutate_stac(StacSession::clear_aoi);
                    needs_repaint = true;
                }
                StacUiAction::CopyAoiGeoJson => {
                    if let Some(json) = self.scene.stac().export_aoi_geojson() {
                        ctx.copy_text(json);
                        self.panels
                            .stac
                            .set_copy_notice("Copied AOI GeoJSON.".to_owned());
                        needs_repaint = true;
                    }
                }
                StacUiAction::CopyAoiWkt => {
                    if let Some(wkt) = self.scene.stac().export_aoi_wkt() {
                        ctx.copy_text(wkt);
                        self.panels
                            .stac
                            .set_copy_notice("Copied AOI WKT.".to_owned());
                        needs_repaint = true;
                    }
                }
                StacUiAction::SelectItem(idx) => {
                    needs_repaint |= self.scene.mutate_stac(|s| s.set_selected(Some(idx)));
                }
                StacUiAction::HoverItem(idx) => {
                    needs_repaint |= self.scene.mutate_stac(|s| s.set_hovered(idx));
                }
                StacUiAction::ZoomToExtent(bounds) => {
                    self.focus_footprint(bounds);
                    needs_repaint = true;
                }
                StacUiAction::StreamCog(spec) => {
                    let req = self
                        .scene
                        .stac()
                        .build_cog_request(spec, &self.storage.settings().stac);
                    if let Err(err) = self.scene.begin_open_remote_cog(req) {
                        self.scene.mutate_stac(|s| s.set_error(err));
                    } else {
                        self.scene.mutate_stac(StacSession::clear_error);
                    }
                    needs_repaint = true;
                }
                StacUiAction::OpenRecipe {
                    title,
                    recipe_id,
                    qa_schema,
                    auth_mode,
                    bands,
                    qa,
                } => {
                    let req = self.scene.stac().build_recipe_request(
                        crate::stac::StacRecipeStreamSpec {
                            title,
                            recipe_id,
                            qa_schema,
                            auth_mode,
                            bands,
                            qa,
                        },
                        &self.storage.settings().stac,
                    );
                    if let Err(err) = self.scene.begin_open_remote_band_math(req) {
                        self.scene.mutate_stac(|s| s.set_error(err));
                    } else {
                        self.scene.mutate_stac(StacSession::clear_error);
                    }
                    needs_repaint = true;
                }
                StacUiAction::CreateTimeline { group_key, mode } => {
                    let stac_settings = self.storage.settings().stac.clone();
                    match self
                        .scene
                        .stac()
                        .build_timeline_request(&group_key, mode, &stac_settings)
                        .and_then(|req| self.scene.open_timeline(req))
                    {
                        Ok(_) => {
                            self.scene.mutate_stac(StacSession::clear_error);
                            self.open_sidebar();
                            self.persist_session_snapshot(false, &[]);
                        }
                        Err(err) => {
                            self.scene.mutate_stac(|s| s.set_error(err));
                        }
                    }
                    needs_repaint = true;
                }
                StacUiAction::OpenGlobalDemMosaic => {
                    match self
                        .scene
                        .open_dem_mosaic(DemMosaicOpenRequest::cop_dem_glo30())
                    {
                        Ok(_) => {
                            self.scene.mutate_stac(StacSession::clear_error);
                            self.open_sidebar();
                            self.persist_session_snapshot(false, &[]);
                            self.set_status_notice(
                                "Added COP-DEM GLO-30 Global DEM. Zoom in to stream 30 m terrain tiles."
                                    .to_owned(),
                            );
                        }
                        Err(err) => {
                            self.scene.mutate_stac(|s| s.set_error(err));
                        }
                    }
                    needs_repaint = true;
                }
                StacUiAction::OpenLiveSentinel2Mosaic => {
                    match self
                        .scene
                        .open_catalog_mosaic(crate::layers::CatalogMosaicOpenRequest::default())
                    {
                        Ok(_) => {
                            self.scene.mutate_stac(StacSession::clear_error);
                            self.open_sidebar();
                            self.persist_session_snapshot(false, &[]);
                            self.set_status_notice(
                                "Added Sentinel-2 L2A Live Mosaic. Zoom in to stream 10 m scenes."
                                    .to_owned(),
                            );
                        }
                        Err(err) => {
                            self.scene.mutate_stac(|s| s.set_error(err));
                        }
                    }
                    needs_repaint = true;
                }
                StacUiAction::OpenStacSettings => {
                    self.open_settings_tab(SettingsTab::StacCloud);
                    needs_repaint = true;
                }
            }
        }
        needs_repaint
    }

    pub(in crate::app) fn apply_crs_picker_action(&mut self, action: CrsPickerAction) -> bool {
        match action {
            CrsPickerAction::ApplyToLayer(id, crs_override) => {
                match self.scene.override_overlay_crs(id, crs_override) {
                    Ok(bounds) => {
                        self.panels.layers.clear_error();
                        if let Some(b) = bounds {
                            self.focus_footprint(b);
                        }
                        self.persist_session_snapshot(false, &[]);
                    }
                    Err(err) => {
                        self.panels.layers.push_error(err);
                    }
                }
                true
            }
            CrsPickerAction::OpenPathWithCrs(path, crs_override) => {
                self.open_user_paths(vec![path], Some(crs_override));
                true
            }
        }
    }
}
