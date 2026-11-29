//! Asynchronous [`SceneIoEvent`] draining and post-open / failure
//! bookkeeping for [`VeldmapApp`].

use std::path::PathBuf;

use veldmap_core::geo::FootprintBounds;

use crate::layers::{LayerId, OverlayIoEvent, RemoteLayerKind};
use crate::scene::SceneIoEvent;
use crate::ui::workbench::WorkbenchTab;
use crate::vectors::VectorIoEvent;

use super::VeldmapApp;
use super::restore_tracker::RestoredEntryKind;

struct OpenedLayerParams {
    kind: RestoredEntryKind,
    opened_layer_id: Option<LayerId>,
    local_path: Option<PathBuf>,
    bounds: Option<FootprintBounds>,
    fly_to: bool,
    restore_id: Option<u64>,
}

impl VeldmapApp {
    /// Shared post-open bookkeeping for local rasters, local vectors, and
    /// remote COGs / BandMath layers: consumes restore tracking, places the
    /// layer in original painter's order, and optionally focuses its footprint.
    fn finish_opened_layer(
        &mut self,
        params: OpenedLayerParams,
        newly_opened_paths: &mut Vec<PathBuf>,
        session_changed: &mut bool,
    ) {
        let is_local = params.local_path.is_some();
        if is_local {
            self.panels.layers.on_layer_opened();
            if params.restore_id.is_none() {
                self.open_workbench_tab(WorkbenchTab::Layers);
            }
        } else if params.restore_id.is_none() && !self.panels.workbench_open {
            self.open_workbench_tab(WorkbenchTab::Layers);
        }

        let saved_slot = self.restore_tracker.on_opened(
            params.restore_id,
            params.opened_layer_id,
            params.kind,
            params.local_path.as_deref(),
        );
        if let Some(lid) = params.opened_layer_id {
            self.place_restored_layer_in_order(lid, saved_slot);
        }
        if params.restore_id.is_none()
            && let Some(path) = params.local_path
        {
            newly_opened_paths.push(path);
        }
        *session_changed = true;
        if params.fly_to
            && let Some(b) = params.bounds
        {
            self.focus_footprint(b);
        }
    }

    fn handle_layer_failed(
        &mut self,
        kind: RestoredEntryKind,
        path: PathBuf,
        error: String,
        can_assign_crs: bool,
        restore_id: Option<u64>,
    ) {
        if self.restore_tracker.on_failed(restore_id, &error) {
            tracing::warn!(
                kind = kind.label(),
                path = %path.display(),
                error = %error,
                "Saved workspace layer unavailable; preserving entry in session.json"
            );
        } else {
            tracing::warn!(
                kind = kind.label(),
                path = %path.display(),
                error = %error,
                "Failed to open layer"
            );
            self.panels
                .layers
                .note_failed_path(path, error, can_assign_crs);
            self.open_workbench_tab(WorkbenchTab::Layers);
        }
    }

    pub(super) fn drain_scene_io_events(&mut self) -> bool {
        let (events, stac_changed) = self.scene.poll_io_events();
        if events.is_empty() {
            return stac_changed;
        }
        let mut session_changed = false;
        let mut newly_opened_paths: Vec<PathBuf> = Vec::new();
        for event in events {
            match event {
                SceneIoEvent::Raster(OverlayIoEvent::Opened {
                    id,
                    path,
                    bounds,
                    fly_to,
                    restore_id,
                }) => {
                    tracing::info!(?id, path = %path.display(), "Opened local overlay layer");
                    self.finish_opened_layer(
                        OpenedLayerParams {
                            kind: RestoredEntryKind::LocalRaster,
                            opened_layer_id: Some(id),
                            local_path: Some(path),
                            bounds,
                            fly_to,
                            restore_id,
                        },
                        &mut newly_opened_paths,
                        &mut session_changed,
                    );
                }
                SceneIoEvent::Raster(OverlayIoEvent::Reloaded { id }) => {
                    tracing::info!(?id, "Reloaded local overlay layer");
                    self.panels.layers.clear_error();
                }
                SceneIoEvent::Raster(OverlayIoEvent::ReloadFailed {
                    path,
                    error,
                    can_assign_crs,
                }) => {
                    tracing::warn!(
                        path = %path.display(),
                        error = %error,
                        "Failed to reload local overlay layer"
                    );
                    self.panels
                        .layers
                        .note_failed_path(path, error, can_assign_crs);
                    self.open_workbench_tab(WorkbenchTab::Layers);
                }
                SceneIoEvent::Raster(OverlayIoEvent::Failed {
                    path,
                    error,
                    can_assign_crs,
                    restore_id,
                }) => {
                    self.handle_layer_failed(
                        RestoredEntryKind::LocalRaster,
                        path,
                        error,
                        can_assign_crs,
                        restore_id,
                    );
                }
                SceneIoEvent::Raster(OverlayIoEvent::RemoteOpened {
                    id,
                    title,
                    display_url,
                    kind,
                    bounds,
                    fly_to,
                    restore_id,
                }) => {
                    tracing::info!(?id, ?kind, title = %title, url = %display_url, "Opened remote overlay layer");
                    let restored_kind = match kind {
                        RemoteLayerKind::SingleCog => RestoredEntryKind::RemoteCog,
                        RemoteLayerKind::BandMath => RestoredEntryKind::BandMath,
                    };
                    self.finish_opened_layer(
                        OpenedLayerParams {
                            kind: restored_kind,
                            opened_layer_id: Some(id),
                            local_path: None,
                            bounds,
                            fly_to,
                            restore_id,
                        },
                        &mut newly_opened_paths,
                        &mut session_changed,
                    );
                }
                SceneIoEvent::Raster(OverlayIoEvent::RemoteFailed {
                    title,
                    display_url,
                    kind,
                    error,
                    restore_id,
                }) => {
                    if self.restore_tracker.on_failed(restore_id, &error) {
                        tracing::warn!(
                            ?kind,
                            title = %title,
                            url = %display_url,
                            error = %error,
                            "Saved remote overlay layer unavailable; preserving entry in session.json"
                        );
                    } else {
                        tracing::warn!(
                            ?kind,
                            title = %title,
                            url = %display_url,
                            error = %error,
                            "Failed to open remote overlay layer"
                        );
                        let msg = format!("{} '{title}': {error}", kind.label());
                        if self.panels.workbench_open
                            && self.panels.workbench_tab == WorkbenchTab::CloudStac
                        {
                            self.scene.mutate_stac(|s| s.set_error(msg));
                        } else {
                            self.report_layer_error(msg);
                        }
                    }
                }
                SceneIoEvent::Raster(OverlayIoEvent::TimelineOpened { id, bounds, fly_to }) => {
                    tracing::info!(?id, "Timeline initial epoch ready");
                    if fly_to && let Some(b) = bounds {
                        self.focus_footprint(b);
                    }
                    session_changed = true;
                }
                SceneIoEvent::Vector(VectorIoEvent::Opened {
                    id,
                    path,
                    bounds,
                    fly_to,
                    restore_id,
                }) => {
                    tracing::info!(?id, path = %path.display(), "Opened GeoJSON vector layer");
                    self.finish_opened_layer(
                        OpenedLayerParams {
                            kind: RestoredEntryKind::Vector,
                            opened_layer_id: None,
                            local_path: Some(path),
                            bounds,
                            fly_to,
                            restore_id,
                        },
                        &mut newly_opened_paths,
                        &mut session_changed,
                    );
                }
                SceneIoEvent::Vector(VectorIoEvent::Failed {
                    path,
                    error,
                    restore_id,
                }) => {
                    self.handle_layer_failed(
                        RestoredEntryKind::Vector,
                        path,
                        error,
                        false,
                        restore_id,
                    );
                }
                SceneIoEvent::GeoTiffExported(outcome) => match outcome {
                    Ok(ok) => {
                        let prj_note = if ok.prj_path.is_some() {
                            " (+ .prj)"
                        } else {
                            ""
                        };
                        self.set_status_notice(format!(
                            "Exported {} × {} px Float32 GeoTIFF{prj_note}: {}",
                            ok.width,
                            ok.height,
                            crate::display_name_from_path(&ok.path)
                        ));
                    }
                    Err(err) => {
                        self.set_status_notice(format!("GeoTIFF export failed: {err}"));
                    }
                },
            }
        }
        self.resolve_pending_swipe_if_ready();
        if session_changed || !newly_opened_paths.is_empty() {
            self.persist_session_snapshot(false, &newly_opened_paths);
        }
        true
    }
}
