//! Multi-polygon AOI zonal statistics, 1D pixel time-series, linked globe
//! polygon/pixel highlighting, and RFC 4180 CSV export (`veldmap-app::analytics`).
//!
//! Runs analytical raster scans on a dedicated off-UI-thread
//! [`SingleThreadWorker`] with immediate [`CancelToken`] cancellation, live
//! [`Wakeup`]-driven progress updates, and deterministic shutdown joining in
//! `VeldmapApp::drop`.

mod csv;
mod engine;
mod stats;
mod types;

use std::sync::Arc;

use veldmap_core::geo::{
    DEFAULT_VECTOR_MAX_CHORD_DEG, GeoJsonFeature, GeoJsonFeatureCollection, GeoJsonGeometry,
    GeoPoint, VectorMesh,
};
use veldmap_core::sync::{CancelToken, Wakeup};

use crate::layers::LayerId;
use crate::layers::eval::AnalyticsLayerTarget;
use crate::render::{DrawVectorId, DrawVectorLayer};
use crate::vectors::VectorLayerId;
use crate::worker::SingleThreadWorker;

pub(crate) use csv::export_analytics_csv;
#[cfg(test)]
pub(crate) use csv::{export_pixel_series_csv, export_zonal_series_csv};
#[cfg(test)]
pub(crate) use engine::{run_pixel_series_job, run_zonal_series_job};
pub(crate) use types::{
    AnalyticsAoiOption, AnalyticsMetric, AnalyticsMode, AnalyticsProgress, AnalyticsResult,
    EpochRowStatus, PixelSeriesResult, PolygonEpochRow, WeightMode, ZonalSeriesResult,
};

const ANALYTICS_HIGHLIGHT_FILL: [f32; 4] = [0.18, 0.85, 0.98, 0.28];
const ANALYTICS_HIGHLIGHT_LINE: [f32; 4] = [0.25, 0.95, 1.0, 0.98];

#[derive(Clone, Copy, Debug, PartialEq)]
enum RenderedHighlight {
    Point(GeoPoint),
    Polygon {
        result_gen: u64,
        polygon_index: usize,
    },
}

enum AnalyticsCmd {
    PixelSeries {
        job_id: u64,
        target: Box<AnalyticsLayerTarget>,
        point: GeoPoint,
        metric: AnalyticsMetric,
        cancel: CancelToken,
    },
    ZonalSeries {
        job_id: u64,
        target: Box<AnalyticsLayerTarget>,
        aoi_name: String,
        collection: Arc<GeoJsonFeatureCollection>,
        weighting: WeightMode,
        metric: AnalyticsMetric,
        cancel: CancelToken,
    },
}

enum AnalyticsEvent {
    Progress {
        job_id: u64,
        progress: AnalyticsProgress,
    },
    Finished {
        job_id: u64,
        outcome: Result<AnalyticsResult, String>,
    },
}

/// Controller managing the dedicated analytics worker thread, cancellation,
/// live progress, cached results, and linked chart↔globe highlight geometry.
pub(crate) struct AnalyticsController {
    worker: SingleThreadWorker<AnalyticsCmd, AnalyticsEvent>,
    shutdown: CancelToken,
    active_cancel: CancelToken,
    next_job_id: u64,
    active_job_id: Option<u64>,
    active_layer_id: Option<LayerId>,
    active_vector_id: Option<VectorLayerId>,
    progress: Option<AnalyticsProgress>,
    result: Option<AnalyticsResult>,
    result_gen: u64,
    result_layer_id: Option<LayerId>,
    result_vector_id: Option<VectorLayerId>,
    last_error: Option<String>,
    selected_polygon_idx: Option<usize>,
    hovered_polygon_idx: Option<usize>,
    picked_point: Option<GeoPoint>,
    rendered_highlight: Option<RenderedHighlight>,
    highlight_draw: Option<DrawVectorLayer>,
    highlight_rev: u64,
}

impl AnalyticsController {
    pub(crate) fn new(wakeup: Wakeup, shutdown: CancelToken) -> Self {
        let active_cancel = shutdown.child_token();
        let worker = SingleThreadWorker::spawn("veldmap-analytics", move |rx, tx| {
            while let Ok(cmd) = rx.recv() {
                let wake_prog = Arc::clone(&wakeup);
                let wake_done = Arc::clone(&wakeup);
                match cmd {
                    AnalyticsCmd::PixelSeries {
                        job_id,
                        target,
                        point,
                        metric,
                        cancel,
                    } => {
                        if cancel.is_cancelled() {
                            continue;
                        }
                        let res = engine::run_pixel_series_job(
                            &target,
                            point,
                            metric,
                            &cancel,
                            |progress| {
                                let _ = tx.send(AnalyticsEvent::Progress { job_id, progress });
                                (wake_prog)();
                            },
                        )
                        .map(AnalyticsResult::Pixel);
                        let _ = tx.send(AnalyticsEvent::Finished {
                            job_id,
                            outcome: res,
                        });
                        (wake_done)();
                    }
                    AnalyticsCmd::ZonalSeries {
                        job_id,
                        target,
                        aoi_name,
                        collection,
                        weighting,
                        metric,
                        cancel,
                    } => {
                        if cancel.is_cancelled() {
                            continue;
                        }
                        let res = engine::run_zonal_series_job(
                            &target,
                            &aoi_name,
                            &collection,
                            weighting,
                            metric,
                            &cancel,
                            |progress| {
                                let _ = tx.send(AnalyticsEvent::Progress { job_id, progress });
                                (wake_prog)();
                            },
                        )
                        .map(AnalyticsResult::Zonal);
                        let _ = tx.send(AnalyticsEvent::Finished {
                            job_id,
                            outcome: res,
                        });
                        (wake_done)();
                    }
                }
            }
        });
        Self {
            worker,
            shutdown,
            active_cancel,
            next_job_id: 1,
            active_job_id: None,
            active_layer_id: None,
            active_vector_id: None,
            progress: None,
            result: None,
            result_gen: 0,
            result_layer_id: None,
            result_vector_id: None,
            last_error: None,
            selected_polygon_idx: None,
            hovered_polygon_idx: None,
            picked_point: None,
            rendered_highlight: None,
            highlight_draw: None,
            highlight_rev: 1,
        }
    }

    pub(crate) fn is_running(&self) -> bool {
        self.active_job_id.is_some()
    }

    pub(crate) fn progress(&self) -> Option<&AnalyticsProgress> {
        self.progress.as_ref()
    }

    pub(crate) fn result(&self) -> Option<&AnalyticsResult> {
        self.result.as_ref()
    }

    pub(crate) fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    pub(crate) fn selected_polygon_idx(&self) -> Option<usize> {
        self.selected_polygon_idx
    }

    pub(crate) fn hovered_polygon_idx(&self) -> Option<usize> {
        self.hovered_polygon_idx
    }

    pub(crate) fn picked_point(&self) -> Option<GeoPoint> {
        self.picked_point
    }

    pub(crate) fn draw_highlight_layer(&self) -> Option<&DrawVectorLayer> {
        self.highlight_draw.as_ref()
    }

    pub(crate) const fn highlight_rev(&self) -> u64 {
        self.highlight_rev
    }

    /// Cancel any in-flight analytics scan immediately.
    pub(crate) fn cancel_active(&mut self) {
        self.active_cancel.cancel();
        self.active_cancel = self.shutdown.child_token();
        self.active_job_id = None;
        self.active_layer_id = None;
        self.active_vector_id = None;
        self.progress = None;
    }

    /// Clear transient globe highlight and hover/selection state (e.g. when
    /// closing the Analytics drawer or switching modes) while preserving cached
    /// results and `picked_point` for reopening.
    pub(crate) fn clear_highlight(&mut self) -> bool {
        let had = self.highlight_draw.is_some();
        self.selected_polygon_idx = None;
        self.hovered_polygon_idx = None;
        self.rendered_highlight = None;
        self.highlight_draw = None;
        had
    }

    /// Clear results, selection, and globe highlight (e.g. on workspace reset).
    pub(crate) fn clear(&mut self) -> bool {
        self.cancel_active();
        let had_highlight = self.highlight_draw.is_some();
        self.result = None;
        self.result_layer_id = None;
        self.result_vector_id = None;
        self.last_error = None;
        self.selected_polygon_idx = None;
        self.hovered_polygon_idx = None;
        self.picked_point = None;
        self.rendered_highlight = None;
        self.highlight_draw = None;
        had_highlight
    }

    /// Cancel any active scan and clear cached results/highlights referencing
    /// a removed raster overlay `id`.
    pub(crate) fn invalidate_raster_layer(&mut self, id: LayerId) -> bool {
        let mut changed = false;
        if self.active_layer_id == Some(id) {
            self.cancel_active();
            changed = true;
        }
        if self.result_layer_id == Some(id) {
            changed |= self.clear_result_only();
        }
        changed
    }

    /// Cancel any active zonal scan and clear cached zonal results/highlights
    /// referencing a removed AOI vector layer `id`.
    pub(crate) fn invalidate_vector_layer(&mut self, id: VectorLayerId) -> bool {
        let mut changed = false;
        if self.active_vector_id == Some(id) {
            self.cancel_active();
            changed = true;
        }
        if self.result_vector_id == Some(id) {
            changed |= self.clear_result_only();
        }
        changed
    }

    fn clear_result_only(&mut self) -> bool {
        let had = self.result.is_some() || self.highlight_draw.is_some();
        self.result = None;
        self.result_layer_id = None;
        self.result_vector_id = None;
        self.last_error = None;
        self.selected_polygon_idx = None;
        self.hovered_polygon_idx = None;
        self.rendered_highlight = None;
        self.highlight_draw = None;
        had
    }

    fn prepare_job(
        &mut self,
        layer_id: LayerId,
        vector_layer_id: Option<VectorLayerId>,
        layer_name: &str,
        picked_point: Option<GeoPoint>,
    ) -> (u64, CancelToken) {
        self.cancel_active();
        let job_id = self.next_job_id;
        self.next_job_id = self.next_job_id.saturating_add(1);
        let cancel = self.active_cancel.clone();
        self.active_job_id = Some(job_id);
        self.active_layer_id = Some(layer_id);
        self.active_vector_id = vector_layer_id;
        self.last_error = None;
        self.picked_point = picked_point;
        self.selected_polygon_idx = None;
        self.hovered_polygon_idx = None;
        self.progress = Some(AnalyticsProgress {
            completed_epochs: 0,
            total_epochs: 1,
            completed_chunks: 0,
            total_chunks: 1,
            current_label: layer_name.to_owned(),
        });
        (job_id, cancel)
    }

    /// Queue a 1D pixel time-series scan at `point`.
    pub(crate) fn start_pixel_series(
        &mut self,
        target: AnalyticsLayerTarget,
        point: GeoPoint,
        metric: AnalyticsMetric,
    ) {
        let (job_id, cancel) =
            self.prepare_job(target.layer_id, None, &target.layer_name, Some(point));
        self.rebuild_highlight_geometry();
        if !self.worker.send(AnalyticsCmd::PixelSeries {
            job_id,
            target: Box::new(target),
            point,
            metric,
            cancel,
        }) {
            self.active_job_id = None;
            self.active_layer_id = None;
            self.progress = None;
            self.last_error = Some("Analytics worker is unavailable".to_owned());
        }
    }

    /// Queue a multi-polygon AOI zonal statistics / temporal series scan.
    pub(crate) fn start_zonal_series(
        &mut self,
        target: AnalyticsLayerTarget,
        vector_layer_id: VectorLayerId,
        aoi_name: String,
        collection: Arc<GeoJsonFeatureCollection>,
        weighting: WeightMode,
        metric: AnalyticsMetric,
    ) {
        let (job_id, cancel) = self.prepare_job(
            target.layer_id,
            Some(vector_layer_id),
            &target.layer_name,
            None,
        );
        self.rebuild_highlight_geometry();
        if !self.worker.send(AnalyticsCmd::ZonalSeries {
            job_id,
            target: Box::new(target),
            aoi_name,
            collection,
            weighting,
            metric,
            cancel,
        }) {
            self.active_job_id = None;
            self.active_layer_id = None;
            self.active_vector_id = None;
            self.progress = None;
            self.last_error = Some("Analytics worker is unavailable".to_owned());
        }
    }

    /// Drain worker events without blocking. Returns `true` if visible state
    /// or globe highlight changed.
    pub(crate) fn poll(&mut self) -> bool {
        let mut changed = false;
        while let Some(ev) = self.worker.try_recv() {
            match ev {
                AnalyticsEvent::Progress { job_id, progress } => {
                    if self.active_job_id == Some(job_id) {
                        self.progress = Some(progress);
                        changed = true;
                    }
                }
                AnalyticsEvent::Finished { job_id, outcome } => {
                    if self.active_job_id != Some(job_id) {
                        continue;
                    }
                    self.active_job_id = None;
                    let fin_layer = self.active_layer_id.take();
                    let fin_vector = self.active_vector_id.take();
                    self.progress = None;
                    match outcome {
                        Ok(res) => {
                            self.result_gen = self.result_gen.saturating_add(1);
                            self.result_layer_id = fin_layer;
                            self.result_vector_id = fin_vector;
                            self.result = Some(res);
                            self.last_error = None;
                            self.rebuild_highlight_geometry();
                        }
                        Err(err) if err == "cancelled" => {}
                        Err(err) => {
                            self.last_error = Some(err);
                        }
                    }
                    changed = true;
                }
            }
        }
        changed
    }

    /// Update hovered polygon highlight from the Analytics chart/table. Returns
    /// `true` if globe vector highlight changed.
    pub(crate) fn set_hovered_polygon(&mut self, idx: Option<usize>) -> bool {
        if self.hovered_polygon_idx == idx {
            return false;
        }
        self.hovered_polygon_idx = idx;
        self.rebuild_highlight_geometry()
    }

    /// Update selected polygon highlight from the Analytics chart/table or a
    /// globe click. Returns `true` if globe vector highlight changed.
    pub(crate) fn set_selected_polygon(&mut self, idx: Option<usize>) -> bool {
        if self.selected_polygon_idx == idx {
            return false;
        }
        self.selected_polygon_idx = idx;
        self.rebuild_highlight_geometry()
    }

    /// Hit-test the currently loaded zonal result's polygons at `pt`, selecting
    /// the matching parcel for linked globe↔chart highlighting (or clearing
    /// selection when clicking outside all polygons).
    pub(crate) fn try_select_zonal_polygon_at(&mut self, pt: GeoPoint) -> bool {
        let matched = match &self.result {
            Some(AnalyticsResult::Zonal(zonal)) => zonal
                .polygons
                .iter()
                .find(|p| p.geometry.contains_point(pt))
                .map(|p| p.polygon_index),
            _ => return false,
        };
        if let Some(idx) = matched {
            self.set_selected_polygon(Some(idx))
        } else if self.selected_polygon_idx.is_some() {
            self.set_selected_polygon(None)
        } else {
            false
        }
    }

    /// Serialize the current result to RFC 4180 CSV (`None` if no result).
    pub(crate) fn export_csv(&self) -> Option<(String, String)> {
        let res = self.result.as_ref()?;
        let default_name = match res {
            AnalyticsResult::Pixel(px) => {
                format!(
                    "{}_pixel_timeseries.csv",
                    sanitize_filename_stem(&px.layer_name)
                )
            }
            AnalyticsResult::Zonal(z) => {
                format!("{}_zonal_stats.csv", sanitize_filename_stem(&z.layer_name))
            }
        };
        Some((default_name, export_analytics_csv(res)))
    }

    fn rebuild_highlight_geometry(&mut self) -> bool {
        // Prioritize `picked_point` when present (set on PixelSeries clicks and
        // cleared by `start_zonal_series`) so clicking a pixel immediately shows
        // the point marker even while a previous Zonal result is still cached.
        let desired: Option<(RenderedHighlight, GeoJsonGeometry)> =
            if let Some(pt) = self.picked_point {
                Some((RenderedHighlight::Point(pt), GeoJsonGeometry::Point(pt)))
            } else if let Some(AnalyticsResult::Zonal(zonal)) = &self.result {
                let target_idx = self.hovered_polygon_idx.or(self.selected_polygon_idx);
                target_idx.and_then(|i| zonal.polygons.get(i)).map(|p| {
                    (
                        RenderedHighlight::Polygon {
                            result_gen: self.result_gen,
                            polygon_index: p.polygon_index,
                        },
                        p.geometry.clone(),
                    )
                })
            } else {
                None
            };

        let next_key = desired.as_ref().map(|(k, _)| *k);
        if next_key == self.rendered_highlight {
            return false;
        }
        self.rendered_highlight = next_key;

        let Some((_, geometry)) = desired else {
            let had = self.highlight_draw.is_some();
            self.highlight_draw = None;
            return had;
        };

        let col = GeoJsonFeatureCollection {
            features: vec![GeoJsonFeature::new(None, geometry)],
        };
        let mesh = VectorMesh::from_collection(&col, DEFAULT_VECTOR_MAX_CHORD_DEG);
        if mesh.is_empty() {
            let had = self.highlight_draw.is_some();
            self.highlight_draw = None;
            return had;
        }
        self.highlight_rev = self.highlight_rev.saturating_add(1);
        self.highlight_draw = Some(DrawVectorLayer {
            id: DrawVectorId::AnalyticsHighlight,
            rev: self.highlight_rev,
            opacity: 1.0,
            fill_color: ANALYTICS_HIGHLIGHT_FILL,
            line_color: ANALYTICS_HIGHLIGHT_LINE,
            stroke_width_px: 2.6,
            hatch_spacing_px: 0.0,
            mesh: Arc::new(mesh),
        });
        true
    }

    /// Phase 1 shutdown: cancel any active scan and close the command channel.
    pub(crate) fn begin_shutdown(&mut self) {
        self.active_cancel.cancel();
        self.worker.close_channel();
    }

    /// Phase 3 shutdown: deterministically join the analytics worker thread
    /// before `NetContext` (`tokio::Runtime`) and SQLite teardown.
    pub(crate) fn join(&mut self) {
        self.worker.join();
    }
}

impl Drop for AnalyticsController {
    fn drop(&mut self) {
        self.begin_shutdown();
        self.join();
    }
}

fn sanitize_filename_stem(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('_');
    if trimmed.is_empty() {
        "veldmap_analytics".to_owned()
    } else {
        trimmed.chars().take(48).collect()
    }
}

#[cfg(test)]
#[path = "analytics_tests.rs"]
mod tests;
