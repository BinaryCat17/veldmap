//! Layer list, Cloud/STAC discovery & AOI, and CRS picker action dispatch for
//! [`VeldmapApp`].

use std::path::PathBuf;

use eframe::egui;

use crate::layers::{
    CatalogMosaicCompareMode, CatalogMosaicEdit, CatalogMosaicOpenRequest, OverlayEdit,
    RemoteCogRequest, RemoteCogSourceSpec, TimelineCompareMode, TimelineEdit,
};
use crate::stac::{StacCogAuthMode, StacSession};
use crate::storage::settings::BasemapSelection;
use crate::ui::dialogs::crs_picker::CrsPickerAction;
use crate::ui::dialogs::settings::SettingsTab;
use crate::ui::layers::{EditPersist, LayerUiAction};
use crate::ui::tools::stac::StacUiAction;
use crate::vectors::{VectorEdit, VectorEditTool};

use super::super::VeldmapApp;
use super::super::close_guard::PendingDestructiveAction;

fn is_http_url(raw: &str) -> bool {
    raw.get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
        || raw
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
}

fn title_from_remote_url(url: &str) -> String {
    let without_frag = url.split('#').next().unwrap_or(url);
    let without_query = without_frag.split('?').next().unwrap_or(without_frag);
    without_query
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|seg| !seg.is_empty() && !seg.contains("://"))
        .map(str::to_owned)
        .unwrap_or_else(|| "Remote COG".to_owned())
}

impl VeldmapApp {
    /// Add a seamless worldwide 10 m Sentinel-2 L2A catalog mosaic layer,
    /// flying to streaming altitude when currently zoomed too far out.
    /// Returns `true` when session state became dirty and should be persisted.
    pub(in crate::app) fn add_live_sentinel2(&mut self) -> bool {
        if !self.scene_clock_user_set && !self.has_temporal_context() {
            self.scene
                .restore_scene_clock(veldmap_core::clock::SceneClock::recent_live());
        }
        match self
            .scene
            .open_catalog_mosaic(CatalogMosaicOpenRequest::default())
        {
            Ok(layer_id) => {
                let vh = self.viewport.viewport_height_px().max(240.0);
                let viewport_mpp = self.camera.metres_per_pixel(vh);
                if self.camera.height_m() > 120_000.0 || viewport_mpp > 150.0 {
                    self.zoom_in_to_streaming_altitude(Some(layer_id));
                    self.set_status_notice(
                        "Added Live Sentinel-2 (10 m) — flying to streaming altitude.".to_owned(),
                    );
                } else {
                    self.set_status_notice(
                        "Added Live Sentinel-2 (10 m) — streaming imagery.".to_owned(),
                    );
                }
                true
            }
            Err(err) => {
                self.panels.layers.push_error(err);
                false
            }
        }
    }

    pub(in crate::app) fn apply_layer_actions(
        &mut self,
        actions: Vec<LayerUiAction>,
        frame: &eframe::Frame,
    ) -> bool {
        let mut needs_repaint = false;
        let mut session_dirty = false;
        for action in actions {
            match action {
                LayerUiAction::Workspace(cmd) => {
                    needs_repaint |= self.apply_workspace_command(cmd, frame);
                }
                LayerUiAction::OpenDataTool(tool) => {
                    self.open_data_tool(tool);
                    needs_repaint = true;
                }
                LayerUiAction::AddLiveSentinel2 => {
                    session_dirty |= self.add_live_sentinel2();
                    needs_repaint = true;
                }
                LayerUiAction::SetGraticule(show_graticule) => {
                    needs_repaint |= self
                        .storage
                        .mutate_settings(|s| s.show_graticule = show_graticule);
                }
                LayerUiAction::SelectBasemap(selection) => {
                    needs_repaint |= self.apply_active_basemap(selection);
                }
                LayerUiAction::ConfigureCustomXyz => {
                    self.open_settings_tab(SettingsTab::BasemapsTiles);
                    self.panels
                        .settings
                        .stage_basemap_selection(BasemapSelection::CustomXyz);
                    needs_repaint = true;
                }
                LayerUiAction::OpenTimelineFolderDialog => {
                    self.trigger_open_timeline_folder_dialog(frame);
                    needs_repaint = true;
                }
                LayerUiAction::OpenPathOrUrl(raw) => {
                    let trimmed = raw.trim();
                    if is_http_url(trimmed) {
                        let req = RemoteCogRequest {
                            remote: RemoteCogSourceSpec {
                                url: trimmed.to_owned(),
                                auth_mode: StacCogAuthMode::None,
                                extra_headers: Vec::new(),
                                external_bands: Vec::new(),
                                stac_item_href: None,
                                asset_key: None,
                                refresh_policy: None,
                            },
                            title: title_from_remote_url(trimmed),
                            visible: true,
                            opacity: 1.0,
                            style: None,
                            local_lens: None,
                            fly_to: true,
                            restore_id: None,
                        };
                        if let Err(err) = self.scene.begin_open_remote_cog(req) {
                            self.panels.layers.push_error(err);
                        }
                    } else if !trimmed.is_empty() {
                        self.open_user_paths(vec![PathBuf::from(trimmed)], None);
                    }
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
                    let compare_intent = match edit {
                        OverlayEdit::Timeline(TimelineEdit::SetCompareMode(mode)) => {
                            Some(match mode {
                                TimelineCompareMode::EpochSwipe { .. } => Some(true),
                                TimelineCompareMode::Single => Some(false),
                                TimelineCompareMode::ScalarDiff { .. }
                                | TimelineCompareMode::CrossFade { .. } => None,
                            })
                        }
                        OverlayEdit::CatalogMosaic(CatalogMosaicEdit::SetCompareMode(mode)) => {
                            Some(match mode {
                                CatalogMosaicCompareMode::EpochSwipe => Some(true),
                                CatalogMosaicCompareMode::Single => Some(false),
                                CatalogMosaicCompareMode::ScalarDiff
                                | CatalogMosaicCompareMode::CrossFade { .. } => None,
                            })
                        }
                        _ => None,
                    };
                    let changed = self.scene.edit_overlay(id, edit);
                    if let Some(intent) = compare_intent {
                        match intent {
                            Some(true) => {
                                if changed {
                                    self.activate_intra_layer_swipe(id);
                                    needs_repaint = true;
                                }
                            }
                            Some(false) => {
                                if self.swipe.intra_layer_id() == Some(id) {
                                    self.exit_compare_mode();
                                    needs_repaint = true;
                                }
                            }
                            None => {
                                if self.swipe.intra_layer_id() == Some(id) {
                                    self.deactivate_swipe_curtain_preserving_dates();
                                    needs_repaint = true;
                                }
                            }
                        }
                    }
                    if changed && is_timeline_scrub && self.scene.sync_clock_from_timeline(id) {
                        self.scene_clock_user_set = true;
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
                LayerUiAction::SetLocalLens { id, spec } => {
                    match self.scene.set_local_lens(id, spec.map(|b| *b)) {
                        Ok(changed) => {
                            needs_repaint |= changed;
                            session_dirty |= changed;
                        }
                        Err(err) => {
                            self.panels.layers.push_error(err);
                            needs_repaint = true;
                        }
                    }
                }
                LayerUiAction::SetLocalBandRoleOverride { id, override_entry } => {
                    match self.scene.set_local_band_role_override(id, override_entry) {
                        Ok(changed) => {
                            needs_repaint |= changed;
                            session_dirty |= changed;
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
                LayerUiAction::ZoomInToLayer(id) => {
                    self.zoom_in_to_streaming_altitude(Some(id));
                    needs_repaint = true;
                }
                LayerUiAction::ReloadBypassCache(id) => {
                    if let Err(err) = self.scene.begin_reload_overlay_bypass_cache(id) {
                        tracing::warn!(?id, error = %err, "Failed to queue overlay reload");
                        self.panels.layers.push_error(err);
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
                LayerUiAction::OpenVectorTable(id) => {
                    self.open_inspector_table_for_layer(id);
                    needs_repaint = true;
                }
                LayerUiAction::SaveVectorLayer { id, format } => {
                    self.trigger_save_vector_layer_dialog(id, format, frame);
                    needs_repaint = true;
                }
                LayerUiAction::CreateBandMath(spec) => {
                    match self.scene.create_band_math_from_loaded(spec) {
                        Ok((_id, bounds)) => {
                            self.panels.band_math_builder.on_created();
                            self.panels.layers.clear_error();
                            if let Some(b) = bounds {
                                self.focus_footprint(b);
                            }
                            session_dirty = true;
                        }
                        Err(err) => {
                            self.panels.band_math_builder.set_error(err.clone());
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
            }
        }
        if session_dirty {
            self.persist_session_snapshot(&[]);
        }
        needs_repaint
    }

    pub(in crate::app) fn apply_stac_actions(
        &mut self,
        actions: Vec<StacUiAction>,
        ctx: &egui::Context,
        frame: &eframe::Frame,
    ) -> bool {
        let mut needs_repaint = false;
        for action in actions {
            match action {
                StacUiAction::Workspace(cmd) => {
                    needs_repaint |= self.apply_workspace_command(cmd, frame);
                }
                StacUiAction::Search(request) => {
                    // Auto-default AOI to Current Viewport when clicking Search
                    // with no AOI explicitly set yet.
                    if !self.scene.stac().has_aoi() {
                        if let Some(bbox) = self.viewport.viewport_bbox(&self.camera) {
                            self.deactivate_draw_aoi();
                            self.scene
                                .mutate_stac(|s| s.set_aoi_bbox(bbox, "Viewport".to_owned()));
                        } else {
                            self.scene.mutate_stac(|s| {
                                s.set_error(
                                    "Zoom onto the globe or set an AOI before searching STAC."
                                        .to_owned(),
                                );
                            });
                            needs_repaint = true;
                            continue;
                        }
                    }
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
                    self.toggle_draw_aoi();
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
                            self.open_layers_panel();
                            self.persist_session_snapshot(&[]);
                        }
                        Err(err) => {
                            self.scene.mutate_stac(|s| s.set_error(err));
                        }
                    }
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
                        self.persist_session_snapshot(&[]);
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

#[cfg(test)]
mod tests {
    use super::is_http_url;

    #[test]
    fn is_http_url_handles_ascii_invalid_and_multibyte_utf8_paths_without_panicking() {
        assert!(is_http_url("http://example.com/scene.tif"));
        assert!(is_http_url("https://example.com/scene.tif"));
        assert!(is_http_url("HTTP://EXAMPLE.COM/SCENE.TIF"));
        assert!(is_http_url("HTTPS://example.com/café.tif"));

        assert!(!is_http_url(""));
        assert!(!is_http_url("http:/"));
        assert!(!is_http_url("https:/"));
        assert!(!is_http_url("ftp://example.com/scene.tif"));
        assert!(!is_http_url("café/scene.tif"));
        assert!(!is_http_url("éééé/scene.tif"));
        assert!(!is_http_url("€€€/scene.tif"));
        assert!(!is_http_url("C:\\Users\\café\\scene.tif"));
    }
}
