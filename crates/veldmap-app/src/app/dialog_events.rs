//! Local path opening, native OS file/save dialog triggers, and asynchronous
//! [`FileDialogEvent`] completion handling for [`VeldmapApp`].

use std::path::{Path, PathBuf};

use eframe::egui;

use crate::export::CartographicOverlaySpec;
use crate::layers::{CrsOverride, TimelineEpochSourceSpec, TimelineEpochSpec, TimelineOpenRequest};
use crate::stac::AuthTrust;
use crate::storage::project::is_project_path;
use crate::ui::workbench::WorkbenchTab;

use super::VeldmapApp;
use super::dialogs::{DialogKind, DialogSpawnError, FileDialogEvent};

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
            if let Err(err) = self.dialogs.spawn_load_project_path(proj_path.clone()) {
                let reason = match err {
                    DialogSpawnError::Busy => "another project load is in progress",
                    DialogSpawnError::SpawnFailed => "failed to spawn background project loader",
                };
                self.panels.layers.push_error(format!(
                    "Failed to load project '{}': {reason}",
                    proj_path.display()
                ));
                self.open_workbench_tab(WorkbenchTab::Layers);
                self.restore_deferred_startup_session();
            }
            return;
        }
        for path in paths {
            self.open_local_path(&path, true, crs_override.clone());
        }
    }

    fn restore_deferred_startup_session(&mut self) {
        if let Some((open_layers, open_vectors, swipe)) = self.deferred_startup_session.take() {
            self.queue_restored_session(open_layers, open_vectors, swipe, AuthTrust::LocalSession);
        }
    }

    fn open_local_path(&mut self, path: &Path, fly_to: bool, crs_override: Option<CrsOverride>) {
        if let Err(err) = self.scene.begin_open_local_path(path, fly_to, crs_override) {
            tracing::warn!(path = %path.display(), error = %err, "Failed to queue local layer open");
            self.panels.layers.push_error(err);
            self.open_workbench_tab(WorkbenchTab::Layers);
        }
    }

    pub(super) fn trigger_native_open_dialog(&mut self, frame: &eframe::Frame) {
        if let Err(DialogSpawnError::SpawnFailed) = self.dialogs.spawn_open_files(frame) {
            // Fallback to inline path prompt if spawning the dialog thread failed.
            self.panels.layers.show_open_prompt();
            self.open_workbench_tab(WorkbenchTab::Layers);
        }
    }

    pub(super) fn trigger_open_timeline_folder_dialog(&mut self, frame: &eframe::Frame) {
        if let Err(err) = self.dialogs.spawn_open_folder_timeline(frame) {
            self.set_status_notice(err.notice(DialogKind::Open).to_owned());
        }
    }

    pub(super) fn trigger_save_project_dialog(&mut self, frame: &eframe::Frame) {
        let project = self.build_project_file();
        if let Err(err) = self
            .dialogs
            .spawn_save_project("workspace.veldmap.json", project, frame)
        {
            self.set_status_notice(err.notice(DialogKind::Save).to_owned());
        }
    }

    pub(super) fn trigger_open_project_dialog(&mut self, frame: &eframe::Frame) {
        if let Err(err) = self.dialogs.spawn_open_project(frame) {
            self.set_status_notice(err.notice(DialogKind::Open).to_owned());
        }
    }

    pub(super) fn trigger_export_png_save_dialog(&mut self, frame: &eframe::Frame) {
        if let Err(err) = self
            .dialogs
            .spawn_pick_png_export_path("veldmap_export.png", frame)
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
                        let title = format!("{} Timeline", crate::display_name_from_path(&dir));
                        let epochs = files
                            .into_iter()
                            .map(|f| TimelineEpochSpec {
                                label: crate::display_name_from_path(&f.path),
                                date_label: f.date_label,
                                sort_key: f.sort_key,
                                cloud_cover: None,
                                source: TimelineEpochSourceSpec::LocalSingle {
                                    path: f.path,
                                    crs_override: None,
                                },
                            })
                            .collect();
                        let req = TimelineOpenRequest::new_default(title, epochs);
                        match self.scene.open_timeline(req) {
                            Ok(_) => {
                                self.panels.layers.clear_error();
                                self.open_workbench_tab(WorkbenchTab::Layers);
                                self.persist_session_snapshot(false, &[]);
                            }
                            Err(err) => {
                                self.panels.layers.push_error(err);
                                self.open_workbench_tab(WorkbenchTab::Layers);
                            }
                        }
                    }
                    Err(err) => {
                        self.panels.layers.push_error(err);
                        self.open_workbench_tab(WorkbenchTab::Layers);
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
                FileDialogEvent::ProjectSaved { path, result } => match result {
                    Ok(()) => {
                        let _ = self.storage.mutate_session(|s| s.record_recent_file(&path));
                        self.set_status_notice(format!(
                            "Saved project {}",
                            crate::display_name_from_path(&path)
                        ));
                    }
                    Err(err) => {
                        self.panels.layers.push_error(err);
                        self.open_workbench_tab(WorkbenchTab::Layers);
                    }
                },
                FileDialogEvent::ProjectLoaded { seq, path, result } => {
                    if seq != self.dialogs.latest_project_load_seq() {
                        continue;
                    }
                    match result {
                        Ok(project) => {
                            self.deferred_startup_session = None;
                            self.apply_loaded_project(project, &path);
                        }
                        Err(err) => {
                            self.panels.layers.push_error(err);
                            self.open_workbench_tab(WorkbenchTab::Layers);
                            self.restore_deferred_startup_session();
                        }
                    }
                }
                FileDialogEvent::PngExportPathPicked(path) => {
                    let opts = self.png_export.options().clone();
                    let ppp = ctx.pixels_per_point();
                    let height_pt = self.viewport.viewport_rect().map_or(
                        self.viewport.viewport_height_px() / f64::from(ppp.max(0.5)),
                        |r| f64::from(r.height()).max(1.0),
                    );
                    let m_per_pt = self.camera.metres_per_pixel(height_pt);
                    let colorbar = self.scene.overlays().topmost_colorbar_info();
                    let caption = opts
                        .include_caption
                        .then(|| opts.caption_text.trim().to_owned())
                        .filter(|s| !s.is_empty());
                    let spec = CartographicOverlaySpec {
                        pixels_per_point: ppp,
                        m_per_pt,
                        heading_deg: self.camera.heading_deg(),
                        include_scale_bar: opts.include_scale_bar,
                        include_north_arrow: opts.include_north_arrow,
                        include_colorbar: opts.include_colorbar,
                        colorbar,
                        caption,
                    };
                    self.png_export.begin_capture(path, spec);
                }
            }
        }
        true
    }
}
