//! Synchronous UI action dispatch (layers, Cloud/STAC discovery & AOI, CRS
//! picker, unified settings, toolbar, geodesic measurement, viewport events,
//! and split-screen swipe) for [`VeldmapApp`].

use eframe::egui;

use crate::analytics::AnalyticsMode;
use crate::format;
use crate::layers::{DemMosaicOpenRequest, LayerId, OverlayEdit, TimelineEdit};
use crate::measure::{MeasureMode, MeasureSession};
use crate::stac::StacSession;
use crate::storage::session::SavedCameraPose;
use crate::storage::settings::BasemapSelection;
use crate::ui::analytics::AnalyticsUiAction;
use crate::ui::basemap::BasemapUiAction;
use crate::ui::clock_bar::ClockBarAction;
use crate::ui::crs_picker::CrsPickerAction;
use crate::ui::hud::SwipeHudAction;
use crate::ui::layers::{EditPersist, LayerUiAction};
use crate::ui::measure::MeasureAction;
use crate::ui::settings::{SettingsAction, SettingsTab};
use crate::ui::stac::StacUiAction;
use crate::ui::toolbar::ToolbarAction;
use crate::ui::workbench::WorkbenchTab;
use crate::vectors::VectorLayerId;

use super::VeldmapApp;
use super::viewport_input::{ViewportEvent, ViewportToolMode};

impl VeldmapApp {
    fn sync_gibs_date_from_clock(&mut self) {
        let iso = self.scene.scene_clock().active_date_iso();
        let _ = self.storage.mutate_settings(|s| s.gibs_date = iso.clone());
        self.panels.settings.set_draft_gibs_date(iso);
    }

    pub(super) fn apply_layer_actions(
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
                LayerUiAction::UseVectorAsStacAoi(id) => {
                    self.use_vector_as_stac_aoi(id);
                    self.open_workbench_tab(WorkbenchTab::CloudStac);
                    needs_repaint = true;
                }
                LayerUiAction::AnalyzeVectorAoi(id) => {
                    self.panels.analytics.open = true;
                    self.panels.analytics.mode = AnalyticsMode::ZonalAoi;
                    self.panels.analytics.selected_vector_id = Some(id);
                    needs_repaint = true;
                }
                LayerUiAction::DrawPolygonAoi => {
                    self.set_measure_mode(MeasureMode::Area);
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

    pub(super) fn apply_stac_actions(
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
                            self.open_workbench_tab(WorkbenchTab::Layers);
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
                            self.open_workbench_tab(WorkbenchTab::Layers);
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
                            self.open_workbench_tab(WorkbenchTab::Layers);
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

    pub(super) fn apply_crs_picker_action(&mut self, action: CrsPickerAction) -> bool {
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

    pub(super) fn apply_settings_action(&mut self, action: SettingsAction) -> bool {
        let mut needs_repaint = false;
        match action {
            SettingsAction::ApplyDraft(draft) => {
                needs_repaint |= self.storage.mutate_settings(|s| draft.apply_into(s));
                needs_repaint |= self.sync_scene_settings();
                self.panels
                    .settings
                    .sync_from_settings(self.storage.settings());
            }
            SettingsAction::AddActiveXyzAsOverlay(draft) => {
                let xyz_valid = draft.xyz.validation_error().is_none();
                let _ = self.storage.mutate_settings(|s| draft.apply_into(s));
                let _ = self.sync_scene_settings();
                if xyz_valid {
                    let xyz_settings = self.storage.settings().xyz.clone();
                    if let Some(profile) =
                        xyz_settings.active_profile().filter(|p| p.is_configured())
                    {
                        self.scene.add_xyz_overlay(
                            crate::basemap::XyzOverlayOpenSpec::from_profile(profile),
                            &xyz_settings,
                        );
                        self.persist_session_snapshot(false, &[]);
                        self.open_workbench_tab(WorkbenchTab::Layers);
                    }
                }
                self.panels
                    .settings
                    .sync_from_settings(self.storage.settings());
                needs_repaint = true;
            }
            SettingsAction::ClearDiskCache => {
                self.storage.request_clear_disk_cache();
                needs_repaint = true;
            }
        }
        needs_repaint
    }

    fn apply_basemap_action(&mut self, action: BasemapUiAction) -> bool {
        let mut needs_repaint = false;
        match action {
            BasemapUiAction::SelectBasemap(selection) => {
                needs_repaint |= self
                    .storage
                    .mutate_settings(|s| s.active_basemap = selection);
                needs_repaint |= self.sync_scene_settings();
                let active_basemap = self.storage.settings().active_basemap;
                self.panels
                    .settings
                    .set_draft_active_basemap(active_basemap);
            }
            BasemapUiAction::ConfigureCustomXyz => {
                self.open_settings_tab(SettingsTab::Basemap);
                self.panels
                    .settings
                    .set_draft_active_basemap(BasemapSelection::CustomXyz);
                needs_repaint = true;
            }
            BasemapUiAction::ToggleSettings => {
                self.toggle_settings();
                needs_repaint = true;
            }
            BasemapUiAction::RetryLive => {
                self.scene.retry_live_and_reconcile();
                needs_repaint = true;
            }
        }
        needs_repaint
    }

    pub(super) fn apply_toolbar_actions(
        &mut self,
        actions: Vec<ToolbarAction>,
        frame: &eframe::Frame,
    ) -> bool {
        let mut needs_repaint = false;
        for action in actions {
            match action {
                ToolbarAction::OpenFileDialog => {
                    self.trigger_native_open_dialog(frame);
                    needs_repaint = true;
                }
                ToolbarAction::OpenPathPrompt => {
                    self.open_workbench_tab(WorkbenchTab::Layers);
                    self.panels.layers.show_open_prompt();
                    needs_repaint = true;
                }
                ToolbarAction::OpenRecentFile(path) => {
                    self.open_user_paths(vec![path], None);
                    needs_repaint = true;
                }
                ToolbarAction::ClearRecentFiles => {
                    let _ = self.storage.mutate_session(|s| s.recent_files.clear());
                    needs_repaint = true;
                }
                ToolbarAction::SaveProjectDialog => {
                    self.trigger_save_project_dialog(frame);
                    needs_repaint = true;
                }
                ToolbarAction::OpenProjectDialog => {
                    self.trigger_open_project_dialog(frame);
                    needs_repaint = true;
                }
                ToolbarAction::OpenExportPngModal => {
                    let caption = self.default_export_caption();
                    self.png_export.open_modal(caption);
                    needs_repaint = true;
                }
                ToolbarAction::OpenExportGeoTiffModal => {
                    if self.scene.geotiff_export().progress().is_some() {
                        self.panels.export_geotiff.open = true;
                    } else {
                        let aois = self.scene.vectors().polygon_aoi_options();
                        let layers = self.scene.overlays().layer_list_entries();
                        let default_layer = layers.last().map(|l| l.id);
                        self.scene.clear_geotiff_export_outcome();
                        self.panels
                            .export_geotiff
                            .open_for_layer(default_layer, &aois);
                    }
                    needs_repaint = true;
                }
                ToolbarAction::ToggleLayersPanel => {
                    self.toggle_workbench_tab(WorkbenchTab::Layers);
                    needs_repaint = true;
                }
                ToolbarAction::ToggleCloudPanel => {
                    self.toggle_workbench_tab(WorkbenchTab::CloudStac);
                    needs_repaint = true;
                }
                ToolbarAction::ShowUnavailableSessionLayers => {
                    self.restore_tracker.unhide_notices();
                    self.open_workbench_tab(WorkbenchTab::Layers);
                    needs_repaint = true;
                }
                ToolbarAction::ToggleMeasureTool => {
                    self.toggle_measure_tool();
                    needs_repaint = true;
                }
                ToolbarAction::ToggleSwipeTool => {
                    self.toggle_swipe_tool();
                    needs_repaint = true;
                }
                ToolbarAction::ToggleAnalyticsPanel => {
                    self.panels.analytics.open = !self.panels.analytics.open;
                    if !self.panels.analytics.open {
                        self.scene.mutate_analytics(|a| a.clear_highlight());
                    }
                    needs_repaint = true;
                }
                ToolbarAction::SaveBookmark(raw_name) => {
                    let pose = SavedCameraPose::from_camera(&self.camera);
                    let name = if raw_name.is_empty() {
                        format::format_lat_lon(pose.lat_deg, pose.lon_deg)
                    } else {
                        raw_name
                    };
                    let _ = self.storage.mutate_session(|s| s.add_bookmark(name, pose));
                    needs_repaint = true;
                }
                ToolbarAction::GoToBookmark(bm) => {
                    self.camera.fly_to_pose(
                        bm.pose.lat_deg,
                        bm.pose.lon_deg,
                        bm.pose.height_m,
                        bm.pose.heading_deg,
                    );
                    needs_repaint = true;
                }
                ToolbarAction::DeleteBookmark(idx) => {
                    let _ = self.storage.mutate_session(|s| s.remove_bookmark(idx));
                    needs_repaint = true;
                }
                ToolbarAction::FocusLocation(loc) => {
                    tracing::info!(
                        lat = loc.lat_deg,
                        lon = loc.lon_deg,
                        radius_deg = loc.radius_deg,
                        kind = ?loc.kind,
                        "Flying camera to parsed location"
                    );
                    self.camera.focus(loc.lat_deg, loc.lon_deg, loc.radius_deg);
                    needs_repaint = true;
                }
                ToolbarAction::SetGraticule(show_graticule) => {
                    needs_repaint |= self
                        .storage
                        .mutate_settings(|s| s.show_graticule = show_graticule);
                }
                ToolbarAction::SetOfflineMode(offline) => {
                    if self.scene.is_offline_locked() {
                        self.set_status_notice(
                            "Offline Mode is locked by --offline / VELDMAP_OFFLINE.".to_owned(),
                        );
                        needs_repaint = true;
                    } else {
                        match self.scene.set_offline_mode(offline) {
                            Ok(changed) => {
                                needs_repaint |=
                                    self.storage.mutate_settings(|s| s.offline_mode = offline);
                                self.panels
                                    .settings
                                    .set_draft_offline_mode(self.storage.settings().offline_mode);
                                if changed {
                                    self.set_status_notice(if offline {
                                        "Switched to Offline Mode (serving warm local caches)."
                                            .to_owned()
                                    } else {
                                        "Switched Online.".to_owned()
                                    });
                                    needs_repaint = true;
                                }
                            }
                            Err(err) => {
                                self.set_status_notice(err);
                                needs_repaint = true;
                            }
                        }
                    }
                }
                ToolbarAction::Basemap(basemap_action) => {
                    needs_repaint |= self.apply_basemap_action(basemap_action);
                }
            }
        }
        needs_repaint
    }

    pub(super) fn apply_clock_bar_actions(&mut self, actions: Vec<ClockBarAction>) -> bool {
        let mut needs_repaint = false;
        for action in actions {
            match action {
                ClockBarAction::SetDate(date) => {
                    if self.scene.set_scene_clock_date(date) {
                        self.sync_gibs_date_from_clock();
                        needs_repaint = true;
                    }
                }
                ClockBarAction::StepDays(delta) => {
                    let next = self.scene.scene_clock().active_date().add_days(delta);
                    if self.scene.set_scene_clock_date(next) {
                        self.sync_gibs_date_from_clock();
                        needs_repaint = true;
                    }
                }
                ClockBarAction::SetMode(mode) => {
                    if self.scene.set_scene_clock_mode(mode) {
                        self.persist_session_snapshot(false, &[]);
                        needs_repaint = true;
                    }
                }
                ClockBarAction::ToggleCompare => {
                    let mut changed = false;
                    if self.scene.scene_clock().comparison().is_some() {
                        changed |= self.scene.clear_scene_clock_comparison();
                        if let Some(swipe_id) = self.swipe.intra_layer_id() {
                            let is_catalog_mosaic =
                                self.scene.overlays().layer_summaries_arc().iter().any(|s| {
                                    s.id == swipe_id
                                        && matches!(
                                            s.kind,
                                            crate::layers::LayerSummaryKind::CatalogMosaic(_)
                                        )
                                });
                            if is_catalog_mosaic {
                                self.set_viewport_tool(ViewportToolMode::Navigate, None);
                                changed = true;
                            }
                        }
                    } else {
                        let date_b = self.scene.scene_clock().active_date();
                        let date_a = date_b.add_days(-30);
                        changed |= self.scene.pin_scene_clock_comparison(date_a, date_b);
                    }
                    if changed {
                        self.persist_session_snapshot(false, &[]);
                        needs_repaint = true;
                    }
                }
                ClockBarAction::SetAutoStreamPaused(paused) => {
                    match self.scene.set_scene_clock_paused(paused) {
                        Ok(changed) => {
                            if changed {
                                self.set_status_notice(if paused {
                                    "Live streaming paused (Metered; serving warm caches)."
                                        .to_owned()
                                } else {
                                    "Live streaming resumed.".to_owned()
                                });
                                self.persist_session_snapshot(false, &[]);
                                needs_repaint = true;
                            }
                        }
                        Err(err) => {
                            self.set_status_notice(err);
                            needs_repaint = true;
                        }
                    }
                }
            }
        }
        needs_repaint
    }

    pub(super) fn apply_measure_action(
        &mut self,
        action: MeasureAction,
        frame: &eframe::Frame,
    ) -> bool {
        match action {
            MeasureAction::SetMode(mode) => {
                self.set_measure_mode(mode);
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
                    self.open_workbench_tab(WorkbenchTab::CloudStac);
                    self.set_status_notice("Measured polygon set as STAC AOI.".to_owned());
                }
                true
            }
            MeasureAction::UseAsZonalAoi => {
                if let Some(poly) = self.scene.measure().polygon_geometry() {
                    self.scene.mutate_measure(|m| m.clear());
                    self.set_viewport_tool(ViewportToolMode::Navigate, None);
                    let (vec_id, name, _) = self.scene.add_drawn_polygon_aoi(poly);
                    self.panels.analytics.open = true;
                    self.panels.analytics.mode = AnalyticsMode::ZonalAoi;
                    self.panels.analytics.selected_vector_id = Some(vec_id);
                    self.set_status_notice(format!("Saved '{name}' for Zonal Stats."));
                }
                true
            }
        }
    }

    pub(super) fn apply_analytics_actions(
        &mut self,
        actions: Vec<AnalyticsUiAction>,
        frame: &eframe::Frame,
    ) -> bool {
        let mut needs_repaint = false;
        for action in actions {
            match action {
                AnalyticsUiAction::Close => {
                    self.panels.analytics.open = false;
                    self.scene.mutate_analytics(|a| a.clear_highlight());
                    needs_repaint = true;
                }
                AnalyticsUiAction::ModeChanged => {
                    needs_repaint |= self.scene.mutate_analytics(|a| a.clear_highlight());
                }
                AnalyticsUiAction::RunZonal {
                    layer_id,
                    vector_layer_id,
                    weighting,
                    metric,
                } => {
                    if let Err(err) = self.scene.start_zonal_analytics(
                        layer_id,
                        vector_layer_id,
                        weighting,
                        metric,
                    ) {
                        self.set_status_notice(err);
                    }
                    needs_repaint = true;
                }
                AnalyticsUiAction::RunPixel { layer_id, metric } => {
                    if let Some(pt) = self.scene.analytics().picked_point()
                        && let Err(err) = self.scene.start_pixel_analytics(layer_id, pt, metric)
                    {
                        self.set_status_notice(err);
                    }
                    needs_repaint = true;
                }
                AnalyticsUiAction::Cancel => {
                    self.scene.mutate_analytics(|a| a.cancel_active());
                    needs_repaint = true;
                }
                AnalyticsUiAction::DrawPolygonAoi => {
                    self.set_measure_mode(MeasureMode::Area);
                    self.set_status_notice(
                        "Click vertices on the globe, then click 'Use as Zonal AOI'.".to_owned(),
                    );
                    needs_repaint = true;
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
                    needs_repaint |= self.scene.mutate_analytics(|a| a.set_selected_polygon(idx));
                }
            }
        }
        needs_repaint
    }

    pub(super) fn apply_viewport_event(&mut self, ctx: &egui::Context, ev: ViewportEvent) -> bool {
        match ev {
            ViewportEvent::MeasurePoint(clicked_pt) => {
                self.scene.mutate_measure(|m| m.add_point(clicked_pt));
                self.panels.measure.clear_notice();
                true
            }
            ViewportEvent::MapClick {
                point: clicked_pt,
                screen_pos,
            } => {
                if !self.panels.analytics.open {
                    let ppp = super::clamped_ppp(ctx);
                    let vp_h_pt = self
                        .viewport
                        .viewport_rect()
                        .map_or(self.viewport.viewport_height_px() / f64::from(ppp), |r| {
                            f64::from(r.height())
                        })
                        .max(1.0);
                    let tol_m = (self.camera.metres_per_pixel(vp_h_pt) * 8.0).clamp(1.0, 50_000.0);
                    let swipe_filter = self.swipe_cursor_filter_at(ctx, screen_pos);
                    self.scene
                        .start_click_inspect(clicked_pt, tol_m, swipe_filter);
                    return true;
                }
                match self.panels.analytics.mode {
                    AnalyticsMode::PixelSeries => {
                        let layers = self.scene.overlays().layer_list_entries();
                        self.panels.analytics.reconcile_layers(&layers);
                        if let Some(layer_id) = self.panels.analytics.selected_layer {
                            let metric = self.panels.analytics.metric;
                            if let Err(err) = self
                                .scene
                                .start_pixel_analytics(layer_id, clicked_pt, metric)
                            {
                                self.set_status_notice(err);
                            }
                            return true;
                        }
                        false
                    }
                    AnalyticsMode::ZonalAoi => self
                        .scene
                        .mutate_analytics(|a| a.try_select_zonal_polygon_at(clicked_pt)),
                }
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
                    self.persist_session_snapshot(false, &[]);
                }
                true
            }
        }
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
            self.persist_session_snapshot(false, &[]);
        }
        changed
    }

    pub(super) fn apply_swipe_action(&mut self, act: SwipeHudAction) -> bool {
        match act {
            SwipeHudAction::SetLeft(id) => self.set_swipe_side(true, id),
            SwipeHudAction::SetRight(id) => self.set_swipe_side(false, id),
            SwipeHudAction::Swap => {
                self.restore_tracker.clear_pending_swipe();
                self.swipe.swap_sides();
                self.persist_session_snapshot(false, &[]);
                true
            }
            SwipeHudAction::Close => {
                self.set_viewport_tool(ViewportToolMode::Navigate, None);
                true
            }
        }
    }
}
