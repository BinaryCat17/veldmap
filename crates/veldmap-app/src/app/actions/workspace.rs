//! Workspace chrome action dispatch (unified Settings, floating Top Bar,
//! 5-tier Omnibar, and bottom Status Bar) for [`VeldmapApp`].

use crate::format;
use crate::layers::{
    DemMosaicOpenRequest, LayerSummaryKind, MAX_DEM_MOSAIC_REGIONAL_MPP, OverlayEdit,
};
use crate::omnibar::OmnibarTarget;
use crate::storage::session::SavedCameraPose;
use crate::ui::WorkspaceCommand;
use crate::ui::dialogs::settings::SettingsAction;
use crate::ui::omnibar::OmnibarAction;
use crate::ui::status_bar::StatusBarAction;
use crate::ui::tools::DataToolKind;
use crate::ui::top_bar::TopBarAction;
use crate::vectors::{VectorEditTool, VectorLayerId};

use super::super::VeldmapApp;

impl VeldmapApp {
    /// Unified dispatch for shared cross-panel [`WorkspaceCommand`] intents
    /// emitted by Top Bar, Omnibar, Layers, STAC, Band Math, Inspector, and
    /// Boundary Editor.
    pub(in crate::app) fn apply_workspace_command(
        &mut self,
        cmd: WorkspaceCommand,
        frame: &eframe::Frame,
    ) -> bool {
        match cmd {
            WorkspaceCommand::OpenFileDialog => {
                self.trigger_native_open_dialog(frame);
                true
            }
            WorkspaceCommand::OpenSettings(tab) => {
                self.open_settings_tab(tab);
                true
            }
            WorkspaceCommand::DrawPolygonAoi => {
                self.create_and_edit_vector_layer(VectorEditTool::DrawPolygon);
                self.set_status_notice(
                    "Click vertices on the globe, then click Finish and Save As .gpkg / .geojson."
                        .to_owned(),
                );
                true
            }
            WorkspaceCommand::AnalyzeVectorAoi(id) => {
                self.open_analytics_zonal(Some(id));
                true
            }
            WorkspaceCommand::UseVectorAsStacAoi(id) => {
                self.use_vector_as_stac_aoi(id);
                self.open_data_tool(DataToolKind::StacSearch);
                true
            }
            WorkspaceCommand::OpenExportGeoTiff(preferred_layer) => {
                self.open_export_geotiff(preferred_layer);
                true
            }
            WorkspaceCommand::OpenStacBrowser => {
                self.open_data_tool(DataToolKind::StacSearch);
                true
            }
            WorkspaceCommand::AttachCopDemGlo30 => {
                if self.attach_cop_dem_glo30() {
                    self.persist_session_snapshot(&[]);
                }
                true
            }
        }
    }

    fn attach_cop_dem_glo30(&mut self) -> bool {
        let existing_dem =
            self.scene
                .overlays()
                .layer_summaries_arc()
                .iter()
                .find_map(|l| match &l.kind {
                    LayerSummaryKind::DemMosaic(dm) => Some((l.id, l.visible, dm.too_coarse)),
                    _ => None,
                });
        if let Some((id, visible, too_coarse)) = existing_dem {
            self.open_layers_panel();
            if !visible {
                let changed = self.scene.edit_overlay(id, OverlayEdit::SetVisible(true));
                if too_coarse {
                    self.zoom_in_to_streaming_altitude(Some(id));
                }
                self.set_status_notice("Enabled Global Terrain (COP-DEM 30 m).".to_owned());
                return changed;
            }
            if too_coarse {
                self.zoom_in_to_streaming_altitude(Some(id));
                self.set_status_notice(
                    "Global Terrain (COP-DEM 30 m) active — flying to streaming altitude."
                        .to_owned(),
                );
            } else {
                self.set_status_notice(
                    "Global Terrain (COP-DEM 30 m) is already visible.".to_owned(),
                );
            }
            return false;
        }
        match self
            .scene
            .open_dem_mosaic(DemMosaicOpenRequest::cop_dem_glo30())
        {
            Ok(_) => {
                self.open_layers_panel();
                let viewport_mpp = self
                    .camera
                    .metres_per_pixel(self.viewport.viewport_height_px());
                let notice = if viewport_mpp > MAX_DEM_MOSAIC_REGIONAL_MPP {
                    "Added Global Terrain (COP-DEM 30 m). Zoom in to stream terrain tiles."
                } else {
                    "Added Global Terrain (COP-DEM 30 m)."
                };
                self.set_status_notice(notice.to_owned());
                true
            }
            Err(err) => {
                self.panels.layers.push_error(err);
                false
            }
        }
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

    fn apply_settings_draft(
        &mut self,
        draft: &crate::storage::settings::AppSettingsDraft,
        apply_basemap_selection: bool,
    ) -> bool {
        let had_temporal = self.has_temporal_context();
        let mut needs_repaint = super::super::apply_settings_draft(
            &mut self.storage,
            &mut self.workspace_basemap_override,
            draft,
            apply_basemap_selection,
        );
        if self.effective_basemap() == crate::storage::settings::BasemapSelection::NasaGibsViirs
            && !self.scene_clock_user_set
            && !had_temporal
        {
            self.scene
                .restore_scene_clock(veldmap_core::clock::SceneClock::recent_live());
        }
        needs_repaint |= self.sync_scene_settings();
        self.panels
            .settings
            .sync_from_settings(self.storage.settings());
        needs_repaint
    }

    fn reload_fallback_font_if_changed(&mut self, ctx: &eframe::egui::Context) -> bool {
        let desired = self.storage.settings().fallback_font_path.clone();
        if desired == self.loaded_fallback_font_path
            && self.fallback_font_bytes.is_some() == desired.is_some()
        {
            return false;
        }
        let had_bytes = self.fallback_font_bytes.is_some();
        self.loaded_fallback_font_path = desired.clone();
        match desired.as_deref() {
            Some(path) => match crate::fonts::load_fallback_font_bytes(path) {
                Ok(bytes) => {
                    self.fallback_font_bytes = Some(bytes);
                    self.panels.settings.set_fallback_font_error(None);
                }
                Err(err) => {
                    self.fallback_font_bytes = None;
                    self.panels.settings.set_fallback_font_error(Some(err));
                }
            },
            None => {
                self.fallback_font_bytes = None;
                self.panels.settings.set_fallback_font_error(None);
            }
        }
        if had_bytes || self.fallback_font_bytes.is_some() {
            ctx.set_fonts(crate::fonts::build_font_definitions_with_fallback(
                self.fallback_font_bytes.as_ref(),
            ));
        }
        true
    }

    pub(in crate::app) fn apply_settings_action(
        &mut self,
        ctx: &eframe::egui::Context,
        action: SettingsAction,
        frame: &eframe::Frame,
    ) -> bool {
        match action {
            SettingsAction::ApplyDraft {
                draft,
                apply_basemap_selection,
                close_after_save,
            } => {
                let _ = self.apply_settings_draft(&draft, apply_basemap_selection);
                let _ = self.reload_fallback_font_if_changed(ctx);
                if close_after_save {
                    self.panels.settings.close();
                }
                self.set_status_notice("Settings saved".to_owned());
            }
            SettingsAction::AddActiveXyzAsOverlay(draft) => {
                let xyz_valid = draft.xyz.validation_error().is_none();
                let _ = self.apply_settings_draft(&draft, false);
                let _ = self.reload_fallback_font_if_changed(ctx);
                if xyz_valid {
                    let xyz_settings = self.storage.settings().xyz.clone();
                    if let Some(profile) =
                        xyz_settings.active_profile().filter(|p| p.is_configured())
                    {
                        self.scene.add_xyz_overlay(
                            crate::basemap::XyzOverlayOpenSpec::from_profile(profile),
                            &xyz_settings,
                        );
                        self.persist_session_snapshot(&[]);
                        self.open_layers_panel();
                    }
                }
            }
            SettingsAction::BrowseFallbackFont => {
                self.trigger_pick_fallback_font_dialog(frame);
            }
            SettingsAction::ClearDiskCache => {
                self.storage.request_clear_disk_cache();
            }
        }
        true
    }

    pub(in crate::app) fn apply_top_bar_actions(
        &mut self,
        ctx: &eframe::egui::Context,
        actions: Vec<TopBarAction>,
        frame: &eframe::Frame,
    ) -> bool {
        let mut needs_repaint = false;
        for action in actions {
            match action {
                TopBarAction::NewWorkspace => {
                    self.request_new_workspace();
                    needs_repaint = true;
                }
                TopBarAction::Workspace(cmd) => {
                    needs_repaint |= self.apply_workspace_command(cmd, frame);
                }
                TopBarAction::OpenTimelineFolderDialog => {
                    self.trigger_open_timeline_folder_dialog(frame);
                    needs_repaint = true;
                }
                TopBarAction::OpenPathPrompt => {
                    self.open_layers_panel();
                    self.panels.layers.show_open_prompt();
                    needs_repaint = true;
                }
                TopBarAction::OpenRecentFile(path) => {
                    self.open_user_paths(vec![path], None);
                    needs_repaint = true;
                }
                TopBarAction::ClearRecentFiles => {
                    let _ = self.storage.mutate_session(|s| s.recent_files.clear());
                    needs_repaint = true;
                }
                TopBarAction::SaveProjectDialog => {
                    self.trigger_save_project_dialog(frame);
                    needs_repaint = true;
                }
                TopBarAction::OpenProjectDialog => {
                    self.trigger_open_project_dialog(frame);
                    needs_repaint = true;
                }
                TopBarAction::OpenExportPngModal => {
                    let caption = self.default_export_caption();
                    self.png_export.open_modal(caption);
                    needs_repaint = true;
                }
                TopBarAction::Quit => {
                    ctx.send_viewport_cmd(eframe::egui::ViewportCommand::Close);
                    needs_repaint = true;
                }
                TopBarAction::ToggleLayersPanel => {
                    self.toggle_layers_panel();
                    needs_repaint = true;
                }
                TopBarAction::ToggleInspectorPanel => {
                    if self.panels.inspector.open {
                        self.close_inspector();
                    } else {
                        self.open_inspector();
                    }
                    needs_repaint = true;
                }
                TopBarAction::ToggleSettings => {
                    self.toggle_settings();
                    needs_repaint = true;
                }
                TopBarAction::ToggleQuickHelp => {
                    self.panels.quick_help_open = !self.panels.quick_help_open;
                    needs_repaint = true;
                }
                TopBarAction::ShowUnavailableSessionLayers => {
                    self.restore_tracker.unhide_notices();
                    self.open_layers_panel();
                    needs_repaint = true;
                }
                TopBarAction::SaveBookmark(raw_name) => {
                    let pose = SavedCameraPose::from_camera(&self.camera);
                    let name = if raw_name.is_empty() {
                        format::format_lat_lon(pose.lat_deg, pose.lon_deg)
                    } else {
                        raw_name
                    };
                    let _ = self.storage.mutate_session(|s| s.add_bookmark(name, pose));
                    needs_repaint = true;
                }
                TopBarAction::GoToBookmark(bm) => {
                    self.viewport.cancel_smooth_zoom();
                    self.camera.fly_to_pose(
                        bm.pose.lat_deg,
                        bm.pose.lon_deg,
                        bm.pose.height_m,
                        bm.pose.heading_deg,
                    );
                    needs_repaint = true;
                }
                TopBarAction::RenameBookmark(idx, name) => {
                    let _ = self
                        .storage
                        .mutate_session(|s| s.rename_bookmark(idx, name));
                    needs_repaint = true;
                }
                TopBarAction::DeleteBookmark(idx) => {
                    let _ = self.storage.mutate_session(|s| s.remove_bookmark(idx));
                    needs_repaint = true;
                }
                TopBarAction::Omnibar(omnibar_action) => {
                    needs_repaint |= self.apply_omnibar_action(omnibar_action);
                }
            }
        }
        needs_repaint
    }

    fn apply_omnibar_action(&mut self, action: OmnibarAction) -> bool {
        match action {
            OmnibarAction::QueryChanged(query) => {
                // Local Tiers 1-4 recompute strictly synchronously (< 1 ms, 0 HTTP).
                // Never issue online requests during autocomplete typing.
                let _ = self.omnibar.update_local(
                    &query,
                    &self.storage.session().bookmarks,
                    self.scene.vectors(),
                );
                true
            }
            OmnibarAction::SelectSuggestion(target) => {
                self.scene.clear_online_geocode();
                match target {
                    OmnibarTarget::Location(loc) => {
                        tracing::info!(
                            lat = loc.lat_deg,
                            lon = loc.lon_deg,
                            radius_deg = loc.radius_deg,
                            kind = ?loc.kind,
                            "Flying camera to Omnibar parsed coordinate"
                        );
                        self.focus_in_safe_rect(loc.lat_deg, loc.lon_deg, loc.radius_deg);
                        self.omnibar_anchor = Some((loc.lat_deg, loc.lon_deg));
                    }
                    OmnibarTarget::Bookmark(bm) => {
                        self.viewport.cancel_smooth_zoom();
                        self.camera.fly_to_pose(
                            bm.pose.lat_deg,
                            bm.pose.lon_deg,
                            bm.pose.height_m,
                            bm.pose.heading_deg,
                        );
                        self.omnibar_anchor = Some((bm.pose.lat_deg, bm.pose.lon_deg));
                    }
                    OmnibarTarget::VectorFeature {
                        feature_ref,
                        bounds,
                    } => {
                        let _ = self.scene.select_feature(Some(feature_ref));
                        self.panels.inspector.table_vector_id = Some(feature_ref.layer_id);
                        if let Some(b) = bounds {
                            self.focus_footprint(b);
                            self.omnibar_anchor = Some((b.lat, b.lon));
                        }
                    }
                    OmnibarTarget::Coordinates {
                        lat_deg,
                        lon_deg,
                        radius_deg,
                        max_height_m,
                        label,
                    } => {
                        tracing::info!(
                            lat = lat_deg,
                            lon = lon_deg,
                            radius_deg,
                            ?max_height_m,
                            label = %label,
                            "Flying camera to Omnibar place"
                        );
                        self.focus_in_safe_rect_with_max_height(
                            lat_deg,
                            lon_deg,
                            radius_deg,
                            max_height_m,
                        );
                        self.omnibar_anchor = Some((lat_deg, lon_deg));
                    }
                }
                true
            }
            OmnibarAction::SubmitOnlineSearch(query) => {
                let cfg = self.storage.settings().geocoder.to_net_config();
                self.scene.submit_online_geocode(&query, cfg)
            }
            OmnibarAction::EnableOnlineSearchAndSubmit(query) => {
                let _ = self.storage.mutate_settings(|s| s.geocoder.enabled = true);
                self.panels
                    .settings
                    .sync_from_settings(self.storage.settings());
                let cfg = self.storage.settings().geocoder.to_net_config();
                let _ = self.scene.submit_online_geocode(&query, cfg);
                self.set_status_notice(
                    "Enabled Online Search (OSM Nominatim) and submitted query.".to_owned(),
                );
                true
            }
            OmnibarAction::Clear => {
                self.scene.clear_online_geocode();
                self.omnibar_anchor = None;
                true
            }
        }
    }

    pub(in crate::app) fn apply_status_bar_action(&mut self, action: StatusBarAction) -> bool {
        match action {
            StatusBarAction::SetOfflineMode(offline) => {
                if self.scene.is_offline_locked() {
                    self.set_status_notice(
                        "Offline Mode is locked by --offline / VELDMAP_OFFLINE.".to_owned(),
                    );
                    return true;
                }
                match self.scene.set_offline_mode(offline) {
                    Ok(changed) => {
                        let mut repaint =
                            self.storage.mutate_settings(|s| s.offline_mode = offline);
                        self.panels
                            .settings
                            .set_draft_offline_mode(self.storage.settings().offline_mode);
                        if changed {
                            self.set_status_notice(if offline {
                                "Switched to Offline Mode (using local cached tiles only)."
                                    .to_owned()
                            } else {
                                "Switched Online.".to_owned()
                            });
                            repaint = true;
                        }
                        repaint
                    }
                    Err(err) => {
                        self.set_status_notice(err);
                        true
                    }
                }
            }
            StatusBarAction::SetAutoStreamPaused(paused) => {
                match self.scene.set_scene_clock_paused(paused) {
                    Ok(changed) => {
                        if changed {
                            self.set_status_notice(if paused {
                                "Background auto-streaming paused (Metered; local cached tiles and explicit actions remain active)."
                                    .to_owned()
                            } else {
                                "Background auto-streaming resumed.".to_owned()
                            });
                            true
                        } else {
                            false
                        }
                    }
                    Err(err) => {
                        self.set_status_notice(err);
                        true
                    }
                }
            }
            StatusBarAction::RetryLive => {
                self.scene.retry_live_and_reconcile();
                true
            }
            StatusBarAction::SelectBasemap(selection) => self.apply_active_basemap(selection),
            StatusBarAction::ConfigureCustomXyz => {
                self.open_settings_tab(crate::ui::dialogs::settings::SettingsTab::BasemapsTiles);
                self.panels
                    .settings
                    .stage_basemap_selection(crate::storage::settings::BasemapSelection::CustomXyz);
                true
            }
        }
    }
}
