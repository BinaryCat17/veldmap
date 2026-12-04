//! Local path opening, native OS file/save dialog triggers, and asynchronous
//! [`FileDialogEvent`] completion handling for [`VeldmapApp`].

use std::path::{Path, PathBuf};
use std::sync::Arc;

use eframe::egui;

use crate::export::CartographicOverlaySpec;
use crate::layers::{CrsOverride, TimelineOpenRequest};
use crate::stac::AuthTrust;
use crate::storage::project::is_project_path;

use super::VeldmapApp;
use super::dialogs::{DialogKind, DialogSpawnError, FileDialogEvent, PendingGeoTiffExport};
use super::viewport_bridge::clamped_ppp;

impl VeldmapApp {
    /// Open a user-initiated batch of local paths (drag-and-drop, native file
    /// dialog, CLI args, or path prompt), clearing previous layer errors once
    /// per batch so multi-file errors are preserved together.
    ///
    /// If the batch contains a `.veldmap.json` project file, it is loaded off
    /// the UI thread via [`super::dialogs::DialogHost::spawn_load_project_path`]
    /// without queuing sibling files from the same batch.
    pub(super) fn open_user_paths(
        &mut self,
        paths: Vec<PathBuf>,
        crs_override: Option<CrsOverride>,
    ) {
        if paths.is_empty() {
            return;
        }
        self.panels.layers.clear_error();
        if let Some(proj_path) = paths.iter().find(|p| is_project_path(p)).cloned() {
            if let Err(reason) = self.dialogs.spawn_load_project_path(proj_path.clone()) {
                self.report_layer_error(format!(
                    "Failed to load project '{}': {reason}",
                    proj_path.display()
                ));
                self.restore_deferred_startup_session();
            }
            return;
        }
        for path in paths {
            self.open_local_path(&path, true, crs_override.clone());
        }
    }

    fn restore_deferred_startup_session(&mut self) {
        if let Some(deferred) = self.deferred_startup_session.take() {
            self.queue_restored_session(deferred, AuthTrust::LocalSession);
        }
    }

    fn open_local_path(&mut self, path: &Path, fly_to: bool, crs_override: Option<CrsOverride>) {
        if let Err(err) = self.scene.begin_open_local_path(path, fly_to, crs_override) {
            tracing::warn!(path = %path.display(), error = %err, "Failed to queue local layer open");
            self.report_layer_error(err);
        }
    }

    pub(super) fn trigger_pick_fallback_font_dialog(&mut self, frame: &eframe::Frame) {
        if let Err(err) = self.dialogs.spawn_pick_fallback_font(frame) {
            self.set_status_notice(err.notice(DialogKind::Open).to_owned());
        }
    }

    pub(super) fn trigger_native_open_dialog(&mut self, frame: &eframe::Frame) {
        if let Err(DialogSpawnError::SpawnFailed) = self.dialogs.spawn_open_files(frame) {
            // Fallback to inline path prompt if spawning the dialog thread failed.
            self.panels.layers.show_open_prompt();
            self.open_layers_panel();
        }
    }

    pub(super) fn trigger_open_timeline_folder_dialog(&mut self, frame: &eframe::Frame) {
        if let Err(err) = self.dialogs.spawn_open_folder_timeline(frame) {
            self.set_status_notice(err.notice(DialogKind::Open).to_owned());
        }
    }

    pub(super) fn trigger_save_project_dialog(&mut self, frame: &eframe::Frame) {
        let project = self.build_project_file();
        let has_unsaved_vectors = self.has_unsaved_vector_edits();
        if let Err(err) = self.dialogs.spawn_save_project(
            "workspace.veldmap.json",
            project,
            has_unsaved_vectors,
            frame,
        ) {
            self.set_status_notice(err.notice(DialogKind::Save).to_owned());
        }
    }

    pub(super) fn trigger_open_project_dialog(&mut self, frame: &eframe::Frame) {
        if let Err(err) = self.dialogs.spawn_open_project(frame) {
            self.set_status_notice(err.notice(DialogKind::Open).to_owned());
        }
    }

    pub(super) fn trigger_export_png_save_dialog(
        &mut self,
        request: crate::export::PendingPngExport,
        frame: &eframe::Frame,
    ) {
        if let Err(err) =
            self.dialogs
                .spawn_pick_png_export_path("veldmap_export.png", request, frame)
        {
            self.set_status_notice(err.notice(DialogKind::Save).to_owned());
        }
    }

    pub(super) fn trigger_export_geotiff_save_dialog(
        &mut self,
        default_name: &str,
        request: PendingGeoTiffExport,
        frame: &eframe::Frame,
    ) {
        if let Err(err) = self
            .dialogs
            .spawn_pick_geotiff_export_path(default_name, request, frame)
        {
            self.set_status_notice(err.notice(DialogKind::Save).to_owned());
        }
    }

    pub(super) fn trigger_save_geojson_dialog(&mut self, payload: String, frame: &eframe::Frame) {
        if let Err(err) = self
            .dialogs
            .spawn_save_geojson("measurement.geojson", payload, frame)
        {
            self.panels
                .measure
                .set_notice(err.notice(DialogKind::Save).to_owned());
        }
    }

    pub(super) fn trigger_save_csv_dialog(
        &mut self,
        default_name: &str,
        payload: String,
        frame: &eframe::Frame,
    ) {
        if let Err(err) = self.dialogs.spawn_save_csv(default_name, payload, frame) {
            self.set_status_notice(err.notice(DialogKind::Save).to_owned());
        }
    }

    pub(super) fn trigger_save_vector_layer_dialog(
        &mut self,
        layer_id: crate::vectors::VectorLayerId,
        format: crate::vectors::VectorFormatKind,
        frame: &eframe::Frame,
    ) {
        let Some(table) = self.scene.vectors().table(layer_id) else {
            self.set_status_notice("Selected vector layer is no longer loaded.".to_owned());
            return;
        };
        let raw_stem = self
            .scene
            .vectors()
            .layer_name(layer_id)
            .unwrap_or("boundaries");
        let stem = crate::format::sanitize_filename_stem(raw_stem, "boundaries", false, None);
        let default_name = match format {
            crate::vectors::VectorFormatKind::GeoPackage => format!("{stem}.gpkg"),
            _ => format!("{stem}.geojson"),
        };
        if let Err(err) =
            self.dialogs
                .spawn_save_vector_layer(layer_id, &default_name, format, table, frame)
        {
            self.close_guard.clear_resume_after_save();
            let msg = err.notice(DialogKind::Save).to_owned();
            self.scene
                .mutate_vector_edit(|ed, _| ed.set_notice(msg.clone()));
            self.set_status_notice(msg);
        }
    }

    pub(super) fn drain_file_dialog_events(&mut self, ctx: &egui::Context) -> bool {
        let events = self.dialogs.poll();
        if events.is_empty() {
            return false;
        }
        for ev in events {
            match ev {
                FileDialogEvent::OpenFiles(paths) => {
                    self.open_user_paths(paths, None);
                }
                FileDialogEvent::TimelineFolderScanned { dir, result } => match result {
                    Ok(files) => {
                        let req = TimelineOpenRequest::from_scanned_folder(&dir, files);
                        match self.scene.open_timeline(req) {
                            Ok(_) => {
                                self.panels.layers.clear_error();
                                self.open_layers_panel();
                                self.persist_session_snapshot(false, &[]);
                            }
                            Err(err) => {
                                self.report_layer_error(err);
                            }
                        }
                    }
                    Err(err) => {
                        self.report_layer_error(err);
                    }
                },
                FileDialogEvent::GeoJsonSaved { path, result } => match result {
                    Ok(()) => {
                        self.panels
                            .measure
                            .set_notice(format!("Exported to {}", path.display()));
                    }
                    Err(err) => {
                        self.panels
                            .measure
                            .set_notice(format!("Export failed: {err}"));
                    }
                },
                FileDialogEvent::CsvSaved { path, result } => match result {
                    Ok(()) => {
                        self.set_status_notice(format!(
                            "Exported CSV {}",
                            crate::format::display_name_from_path(&path)
                        ));
                    }
                    Err(err) => {
                        self.set_status_notice(format!("CSV export failed: {err}"));
                    }
                },
                FileDialogEvent::ProjectSaved {
                    path,
                    has_unsaved_vectors,
                    result,
                } => match result {
                    Ok(()) => {
                        let _ = self.storage.mutate_session(|s| s.record_recent_file(&path));
                        let name = crate::format::display_name_from_path(&path);
                        let notice = if has_unsaved_vectors {
                            format!(
                                "Saved project {name} (warning: unsaved drawn/edited vector layers were not included until saved to disk)"
                            )
                        } else {
                            format!("Saved project {name}")
                        };
                        self.set_status_notice(notice);
                    }
                    Err(err) => {
                        self.report_layer_error(err);
                    }
                },
                FileDialogEvent::ProjectLoaded { seq, path, result } => {
                    if seq != self.dialogs.latest_project_load_seq() {
                        continue;
                    }
                    match result {
                        Ok(project) => {
                            self.deferred_startup_session = None;
                            self.apply_loaded_project(*project, &path);
                        }
                        Err(err) => {
                            self.report_layer_error(err);
                            self.restore_deferred_startup_session();
                        }
                    }
                }
                FileDialogEvent::PngExportPathPicked { path, request } => {
                    let ppp = clamped_ppp(ctx);
                    let height_pt = self
                        .viewport
                        .viewport_rect()
                        .map_or(self.viewport.viewport_height_px() / f64::from(ppp), |r| {
                            f64::from(r.height()).max(1.0)
                        });
                    let m_per_pt = self.camera.metres_per_pixel(height_pt);
                    let mut spec = CartographicOverlaySpec::from_pending(
                        &request,
                        ppp,
                        m_per_pt,
                        self.camera.heading_deg(),
                    );
                    spec.fallback_font = self.fallback_font_bytes.clone();
                    if !self.png_export.begin_capture(path, spec) {
                        self.set_status_notice("PNG export is already in progress.".to_owned());
                    }
                }
                FileDialogEvent::GeoTiffExportPathPicked { path, request } => {
                    if let crate::export::GeoTiffExportBounds::ActiveAoi(vec_id) = request.bounds
                        && self.scene.vectors().table(vec_id).is_none()
                    {
                        self.set_status_notice(
                            "GeoTIFF export cancelled: selected AOI vector layer was removed."
                                .to_owned(),
                        );
                        continue;
                    }
                    if let Err(err) = self.scene.start_geotiff_export(
                        request.layer_id,
                        path,
                        request.bounds,
                        request.compression,
                        request.viewport_bbox,
                    ) {
                        self.set_status_notice(format!("GeoTIFF export could not start: {err}"));
                    }
                }
                FileDialogEvent::VectorLayerSaved {
                    layer_id,
                    path,
                    format,
                    saved_table,
                    result,
                } => match result {
                    Ok(()) => {
                        let Some(current_table) = self.scene.vectors().table(layer_id) else {
                            self.close_guard.clear_resume_after_save();
                            self.set_status_notice(format!(
                                "Saved {}",
                                crate::format::display_name_from_path(&path)
                            ));
                            continue;
                        };
                        let still_matches_current = Arc::ptr_eq(&current_table, &saved_table);
                        self.scene.mutate_vector_edit(|ed, vecs| {
                            ed.mark_saved_to_path(
                                layer_id,
                                path.clone(),
                                format,
                                still_matches_current,
                                vecs,
                            );
                        });
                        self.persist_session_snapshot(false, std::slice::from_ref(&path));
                        if still_matches_current {
                            self.set_status_notice(format!(
                                "Saved {}",
                                crate::format::display_name_from_path(&path)
                            ));
                            self.maybe_resume_guarded_action_after_save(ctx);
                        } else {
                            self.close_guard.clear_resume_after_save();
                            self.set_status_notice(format!(
                                "Saved {}, but newer unsaved edits remain.",
                                crate::format::display_name_from_path(&path)
                            ));
                        }
                    }
                    Err(err) => {
                        self.close_guard.clear_resume_after_save();
                        self.scene
                            .mutate_vector_edit(|ed, _| ed.set_notice(err.clone()));
                        self.set_status_notice(err);
                    }
                },
                FileDialogEvent::VectorLayerSaveCancelled => {
                    self.close_guard.clear_resume_after_save();
                }
                FileDialogEvent::FallbackFontPicked(path) => {
                    self.panels
                        .settings
                        .set_draft_fallback_font_path(path.to_string_lossy().into_owned());
                }
            }
        }
        true
    }
}
