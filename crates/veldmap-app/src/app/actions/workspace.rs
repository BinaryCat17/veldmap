//! Workspace chrome action dispatch (unified Settings, Basemap selector,
//! top Toolbar, 5-tier Omnibar, bottom Status Bar, and Lenses & Sources
//! Sidebar) for [`VeldmapApp`].

use crate::format;
use crate::layers::{CatalogMosaicOpenRequest, DemMosaicEdit, DemMosaicOpenRequest, OverlayEdit};
use crate::omnibar::OmnibarTarget;
use crate::storage::session::SavedCameraPose;
use crate::storage::settings::BasemapSelection;
use crate::ui::WorkspaceCommand;
use crate::ui::basemap::BasemapUiAction;
use crate::ui::eo_tools::{EoToolKind, EoToolsAction};
use crate::ui::omnibar::OmnibarAction;
use crate::ui::settings::{SettingsAction, SettingsTab};
use crate::ui::sidebar::SidebarAction;
use crate::ui::status_bar::StatusBarAction;
use crate::ui::toolbar::ToolbarAction;
use crate::vectors::{VectorEditTool, VectorLayerId};

use super::super::VeldmapApp;

impl VeldmapApp {
    /// Unified dispatch for shared cross-panel [`WorkspaceCommand`] intents
    /// emitted by Toolbar, Omnibar, Sidebar, Layers, STAC, Context Drawer,
    /// Analytics, and Boundary Editor.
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
            WorkspaceCommand::ActivateStarterSite(site_id) => self.activate_starter_site(&site_id),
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
                self.open_eo_tool(EoToolKind::StacBrowser);
                true
            }
            WorkspaceCommand::OpenExportGeoTiff(preferred_layer) => {
                self.open_export_geotiff(preferred_layer);
                true
            }
            WorkspaceCommand::OpenStacBrowser => {
                self.open_eo_tool(EoToolKind::StacBrowser);
                true
            }
            WorkspaceCommand::AttachCopDemGlo30 => {
                if self.attach_cop_dem_glo30() {
                    self.persist_session_snapshot(false, &[]);
                }
                true
            }
        }
    }

    fn attach_cop_dem_glo30(&mut self) -> bool {
        let has_dem = self
            .scene
            .overlays()
            .layer_summaries_arc()
            .iter()
            .any(|l| matches!(l.kind, crate::layers::LayerSummaryKind::DemMosaic(_)));
        if has_dem {
            return false;
        }
        match self
            .scene
            .open_dem_mosaic(DemMosaicOpenRequest::cop_dem_glo30())
        {
            Ok(_) => {
                self.set_status_notice(
                    "Attached COP-DEM GLO-30 as DEM operand for BandExpr / CHM Builder.".to_owned(),
                );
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
        let mut needs_repaint = super::super::apply_settings_draft(
            &mut self.storage,
            &mut self.workspace_basemap_override,
            draft,
            apply_basemap_selection,
        );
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
    ) -> bool {
        let mut needs_repaint = false;
        match action {
            SettingsAction::ApplyDraft {
                draft,
                apply_basemap_selection,
            } => {
                needs_repaint |= self.apply_settings_draft(&draft, apply_basemap_selection);
                needs_repaint |= self.reload_fallback_font_if_changed(ctx);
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
                        self.persist_session_snapshot(false, &[]);
                        self.open_sidebar();
                    }
                }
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
                needs_repaint |= self.apply_active_basemap(selection);
            }
            BasemapUiAction::ConfigureCustomXyz => {
                self.open_settings_tab(SettingsTab::Basemap);
                self.panels
                    .settings
                    .stage_basemap_selection(BasemapSelection::CustomXyz);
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

    pub(in crate::app) fn apply_toolbar_actions(
        &mut self,
        actions: Vec<ToolbarAction>,
        frame: &eframe::Frame,
    ) -> bool {
        let mut needs_repaint = false;
        for action in actions {
            match action {
                ToolbarAction::Workspace(cmd) => {
                    needs_repaint |= self.apply_workspace_command(cmd, frame);
                }
                ToolbarAction::OpenPathPrompt => {
                    self.panels.sidebar.advanced_open = true;
                    self.open_sidebar();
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
                ToolbarAction::ToggleSidebar => {
                    self.toggle_sidebar();
                    needs_repaint = true;
                }
                ToolbarAction::OpenEoTool(tool) => {
                    self.toggle_eo_tool(tool);
                    needs_repaint = true;
                }
                ToolbarAction::ToggleQuickHelp => {
                    self.panels.quick_help_open = !self.panels.quick_help_open;
                    needs_repaint = true;
                }
                ToolbarAction::ShowUnavailableSessionLayers => {
                    self.restore_tracker.unhide_notices();
                    self.open_sidebar();
                    needs_repaint = true;
                }
                ToolbarAction::ToggleMeasureTool => {
                    self.toggle_measure_tool();
                    needs_repaint = true;
                }
                ToolbarAction::ToggleVectorEditor => {
                    self.toggle_vector_editor();
                    needs_repaint = true;
                }
                ToolbarAction::ToggleSwipeTool => {
                    self.toggle_swipe_tool();
                    needs_repaint = true;
                }
                ToolbarAction::ToggleAnalyticsPanel => {
                    if self.panels.context_drawer.open {
                        self.close_context_drawer();
                    } else {
                        self.panels.context_drawer.open = true;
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
                ToolbarAction::Omnibar(omnibar_action) => {
                    needs_repaint |= self.apply_omnibar_action(omnibar_action, frame);
                }
                ToolbarAction::SetGraticule(show_graticule) => {
                    needs_repaint |= self
                        .storage
                        .mutate_settings(|s| s.show_graticule = show_graticule);
                }
                ToolbarAction::Basemap(basemap_action) => {
                    needs_repaint |= self.apply_basemap_action(basemap_action);
                }
            }
        }
        needs_repaint
    }

    fn apply_omnibar_action(&mut self, action: OmnibarAction, frame: &eframe::Frame) -> bool {
        match action {
            OmnibarAction::QueryChanged(query) => {
                // Local Tiers 1-4 recompute strictly synchronously (< 1 ms, 0 HTTP).
                // Never issue online requests during autocomplete typing.
                let _ = self.omnibar.update_local(
                    &query,
                    self.storage.sites(),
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
                        self.camera.focus(loc.lat_deg, loc.lon_deg, loc.radius_deg);
                    }
                    OmnibarTarget::StarterSite { id } => {
                        let _ = self.activate_starter_site(&id);
                    }
                    OmnibarTarget::SavedSite { id } => {
                        let _ = self.activate_saved_site(&id);
                    }
                    OmnibarTarget::Bookmark(bm) => {
                        self.camera.fly_to_pose(
                            bm.pose.lat_deg,
                            bm.pose.lon_deg,
                            bm.pose.height_m,
                            bm.pose.heading_deg,
                        );
                    }
                    OmnibarTarget::VectorFeature {
                        feature_ref,
                        bounds,
                    } => {
                        let _ = self.scene.select_feature(Some(feature_ref));
                        self.panels.context_drawer.cadastral_vector_id = Some(feature_ref.layer_id);
                        if let Some(b) = bounds {
                            self.focus_footprint(b);
                        }
                    }
                    OmnibarTarget::Coordinates {
                        lat_deg,
                        lon_deg,
                        radius_deg,
                        label,
                    } => {
                        tracing::info!(
                            lat = lat_deg,
                            lon = lon_deg,
                            radius_deg,
                            label = %label,
                            "Flying camera to Omnibar place"
                        );
                        self.camera.focus(lat_deg, lon_deg, radius_deg);
                    }
                }
                true
            }
            OmnibarAction::SubmitOnlineSearch(query) => {
                let cfg = self.storage.settings().geocoder.to_net_config();
                self.scene.submit_online_geocode(&query, cfg)
            }
            OmnibarAction::Clear => {
                self.scene.clear_online_geocode();
                true
            }
            OmnibarAction::Workspace(cmd) => self.apply_workspace_command(cmd, frame),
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
                                "Switched to Offline Mode (serving warm local caches).".to_owned()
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
        }
    }

    pub(in crate::app) fn apply_sidebar_actions(
        &mut self,
        actions: Vec<SidebarAction>,
        frame: &eframe::Frame,
    ) -> bool {
        let mut needs_repaint = false;
        let mut session_dirty = false;
        for action in actions {
            match action {
                SidebarAction::Workspace(cmd) => {
                    needs_repaint |= self.apply_workspace_command(cmd, frame);
                }
                SidebarAction::SelectDomainPack(pack_id) => {
                    self.set_domain_pack(&pack_id);
                    needs_repaint = true;
                }
                SidebarAction::ActivateSavedSite(site_id) => {
                    needs_repaint |= self.activate_saved_site(&site_id);
                }
                SidebarAction::PinCurrentAsSite(raw_name) => {
                    let trimmed = raw_name.trim();
                    let name = if trimmed.is_empty() {
                        let (lat, lon) = self.camera.center();
                        format!("Site · {}", format::format_lat_lon(lat, lon))
                    } else {
                        trimmed.to_owned()
                    };
                    let _ = self.pin_current_as_site(name);
                    needs_repaint = true;
                }
                SidebarAction::DeleteSavedSite(site_id) => {
                    let removed = self.storage.mutate_sites(|s| {
                        let _ = s.remove_site(&site_id);
                    });
                    if removed {
                        self.set_status_notice("Removed pinned site.".to_owned());
                        needs_repaint = true;
                    }
                }
                SidebarAction::OpenCatalogMosaicWithLens(lens) => {
                    let label = lens.label();
                    let req = CatalogMosaicOpenRequest {
                        lens,
                        ..CatalogMosaicOpenRequest::default()
                    };
                    match self.scene.open_catalog_mosaic(req) {
                        Ok(_) => {
                            session_dirty = true;
                            self.set_status_notice(format!(
                                "Added Sentinel-2 L2A Live Mosaic ({label}). Zoom in to stream 10 m scenes."
                            ));
                        }
                        Err(err) => {
                            self.panels.layers.push_error(err);
                        }
                    }
                    needs_repaint = true;
                }
                SidebarAction::OpenBandMathBuilderForRecipe(recipe_id) => {
                    self.open_band_math_builder_for_recipe(&recipe_id);
                    needs_repaint = true;
                }
                SidebarAction::OpenEoTool(tool) => {
                    self.toggle_eo_tool(tool);
                    needs_repaint = true;
                }
                SidebarAction::SetLocalLens { id, spec } => {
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
                SidebarAction::SetLocalBandRoleOverride { id, override_entry } => {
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
                SidebarAction::SetTerrainDrapeEnabled(enabled) => {
                    let _ = self.scene.set_terrain_drape_enabled(enabled);
                    session_dirty = true;
                    needs_repaint = true;
                }
                SidebarAction::EditTerrainDrape(edit) => {
                    let _ = self.scene.edit_terrain_drape(edit);
                    session_dirty = true;
                    needs_repaint = true;
                }
                SidebarAction::SetTerrainDrapeOpacity { opacity, commit } => {
                    if let Some(id) = self.scene.terrain_drape_layer_id() {
                        let changed = self
                            .scene
                            .edit_overlay(id, OverlayEdit::SetOpacity(opacity));
                        needs_repaint |= changed;
                        if commit {
                            session_dirty = true;
                        }
                    }
                }
                SidebarAction::RetryTerrainDrapeFailed => {
                    if let Some(id) = self.scene.terrain_drape_layer_id() {
                        needs_repaint |= self
                            .scene
                            .edit_overlay(id, OverlayEdit::DemMosaic(DemMosaicEdit::RetryFailed));
                    }
                }
            }
        }
        if session_dirty {
            self.persist_session_snapshot(false, &[]);
        }
        needs_repaint
    }

    pub(in crate::app) fn apply_eo_tools_actions(&mut self, actions: Vec<EoToolsAction>) -> bool {
        let mut needs_repaint = false;
        let mut session_dirty = false;
        for action in actions {
            match action {
                EoToolsAction::AttachCopDemGlo30 => {
                    session_dirty |= self.attach_cop_dem_glo30();
                    needs_repaint = true;
                }
            }
        }
        if session_dirty {
            self.persist_session_snapshot(false, &[]);
        }
        needs_repaint
    }
}
