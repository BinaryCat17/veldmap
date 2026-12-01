//! Multi-polygon AOI zonal statistics, 1D pixel time-series, linked globe
//! polygon/pixel highlighting, and RFC 4180 CSV export (`veldmap-app::analytics`).
//!
//! Runs analytical raster scans on a dedicated off-UI-thread
//! [`JobController`] with immediate [`CancelToken`] cancellation, live
//! [`Wakeup`]-driven progress updates, and deterministic shutdown joining in
//! `VeldmapApp::drop`.

mod csv;
mod engine;
mod kpi;
mod stats;
mod types;

use std::sync::Arc;

use veldmap_core::geo::{
    DEFAULT_VECTOR_MAX_CHORD_DEG, FeatureTable, GeoJsonFeature, GeoJsonFeatureCollection,
    GeoJsonGeometry, GeoPoint, VectorMesh,
};
use veldmap_core::sync::{CancelToken, Wakeup};

use crate::layers::LayerId;
use crate::layers::eval::{AnalyticsTargetKind, EvalLayerTarget};
use crate::render::{DrawVectorId, DrawVectorLayer};
use crate::vectors::{FeatureRef, VectorLayerId};
use crate::worker::JobController;

pub(crate) use csv::export_analytics_csv;
#[cfg(test)]
pub(crate) use csv::{export_pixel_series_csv, export_zonal_series_csv};
#[cfg(test)]
pub(crate) use engine::catalog_series_test_helpers;
pub(crate) use engine::{MissingSecondaryMetric, ZonalPassSpec};
#[cfg(test)]
pub(crate) use engine::{run_pixel_series_job, run_zonal_join_job, run_zonal_series_job};
pub(crate) use kpi::{
    AgronomyAlertConfig, BurnSeverityClass, ChoroplethMetric, DEFAULT_ANALYTICS_CHOROPLETH_ALPHA,
    FieldAlertStatus, ForestrySortColumn, LeaderboardSortColumn, build_analytics_choropleth_colors,
    build_field_leaderboard, build_forestry_choropleth_colors, build_forestry_stand_table,
    find_slope_secondary_metric, sort_field_leaderboard, sort_forestry_stand_table,
};
#[cfg(test)]
pub(crate) use kpi::{DEFAULT_AGRONOMY_ALERT_DELTA, QaMaskPercent};
#[cfg(test)]
pub(crate) use types::{
    PolygonZonalStats, SecondaryMetricPolygonRow, SecondaryZonalMetric, ZonalEpochInfo,
};
#[cfg(test)]
pub(crate) mod types_for_test {
    use veldmap_core::geo::{GeoJsonGeometry, GeoPoint, Polygon, Ring};

    use super::types::AoiPolygonInfo;

    pub(crate) fn make_aoi_poly(
        polygon_index: usize,
        feature_row_index: usize,
        id: &str,
        area_m2: f64,
    ) -> AoiPolygonInfo {
        AoiPolygonInfo {
            polygon_index,
            feature_row_index,
            id: id.to_owned(),
            name: id.to_owned(),
            area_m2,
            planar_area_m2: Some(area_m2),
            geometry: GeoJsonGeometry::Polygon(Polygon::new(Ring {
                points: vec![
                    GeoPoint::new(42.03, -93.63),
                    GeoPoint::new(42.03, -93.62),
                    GeoPoint::new(42.04, -93.62),
                    GeoPoint::new(42.04, -93.63),
                    GeoPoint::new(42.03, -93.63),
                ],
            })),
        }
    }
}
pub(crate) use types::{
    AnalyticsMetric, AnalyticsMode, AnalyticsProgress, AnalyticsResult, EpochRowStatus,
    PixelSeriesResult, PolygonEpochRow, WeightMode, ZonalSeriesResult,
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
        target: Box<EvalLayerTarget<AnalyticsTargetKind>>,
        point: GeoPoint,
        metric: AnalyticsMetric,
    },
    ZonalSeries {
        primary: Box<ZonalPassSpec>,
        secondary_passes: Vec<ZonalPassSpec>,
        missing_secondary: Vec<MissingSecondaryMetric>,
        aoi_name: String,
        table: Arc<FeatureTable>,
    },
}

/// Controller managing the dedicated analytics worker thread, cancellation,
/// live progress, cached results, and linked chart↔globe highlight geometry.
pub(crate) struct AnalyticsController {
    jobs: JobController<AnalyticsCmd, AnalyticsProgress, AnalyticsResult>,
    active_layer_ids: Vec<LayerId>,
    active_vector_id: Option<VectorLayerId>,
    result: Option<AnalyticsResult>,
    result_gen: u64,
    result_layer_ids: Vec<LayerId>,
    result_vector_id: Option<VectorLayerId>,
    last_error: Option<String>,
    hovered_polygon_idx: Option<usize>,
    picked_point: Option<GeoPoint>,
    rendered_highlight: Option<RenderedHighlight>,
    highlight_draw: Option<DrawVectorLayer>,
    highlight_rev: u64,
}

impl AnalyticsController {
    pub(crate) fn new(wakeup: Wakeup, shutdown: CancelToken) -> Self {
        let jobs = JobController::spawn(
            "veldmap-analytics",
            wakeup,
            shutdown,
            |cmd, cancel, on_progress| match cmd {
                AnalyticsCmd::PixelSeries {
                    target,
                    point,
                    metric,
                } => engine::run_pixel_series_job(&target, point, metric, cancel, on_progress)
                    .map(AnalyticsResult::Pixel),
                AnalyticsCmd::ZonalSeries {
                    primary,
                    secondary_passes,
                    missing_secondary,
                    aoi_name,
                    table,
                } => engine::run_zonal_join_job(
                    &primary,
                    &secondary_passes,
                    &missing_secondary,
                    &aoi_name,
                    &table,
                    cancel,
                    on_progress,
                )
                .map(AnalyticsResult::Zonal),
            },
        );
        Self {
            jobs,
            active_layer_ids: Vec::new(),
            active_vector_id: None,
            result: None,
            result_gen: 0,
            result_layer_ids: Vec::new(),
            result_vector_id: None,
            last_error: None,
            hovered_polygon_idx: None,
            picked_point: None,
            rendered_highlight: None,
            highlight_draw: None,
            highlight_rev: 1,
        }
    }

    pub(crate) fn is_running(&self) -> bool {
        self.jobs.is_running()
    }

    pub(crate) fn progress(&self) -> Option<&AnalyticsProgress> {
        self.jobs.progress()
    }

    pub(crate) fn result(&self) -> Option<&AnalyticsResult> {
        self.result.as_ref()
    }

    pub(crate) const fn result_gen(&self) -> u64 {
        self.result_gen
    }

    pub(crate) const fn result_vector_id(&self) -> Option<VectorLayerId> {
        self.result_vector_id
    }

    pub(crate) fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    pub(crate) fn hovered_polygon_idx(&self) -> Option<usize> {
        self.hovered_polygon_idx
    }

    /// Resolve the unified [`FeatureRef`] for `polygon_index` inside the
    /// active zonal result (mapping through original `feature_row_index`).
    pub(crate) fn feature_for_polygon(&self, polygon_index: usize) -> Option<FeatureRef> {
        let layer_id = self.result_vector_id?;
        let Some(AnalyticsResult::Zonal(zonal)) = &self.result else {
            return None;
        };
        let poly = zonal.polygons.get(polygon_index)?;
        Some(FeatureRef {
            layer_id,
            row_index: poly.feature_row_index,
        })
    }

    /// Resolve the dense `polygon_index` inside the active zonal result
    /// corresponding to unified [`FeatureRef`] `feature`.
    pub(crate) fn polygon_for_feature(&self, feature: FeatureRef) -> Option<usize> {
        if self.result_vector_id != Some(feature.layer_id) {
            return None;
        }
        let Some(AnalyticsResult::Zonal(zonal)) = &self.result else {
            return None;
        };
        zonal
            .polygons
            .iter()
            .find(|p| p.feature_row_index == feature.row_index)
            .map(|p| p.polygon_index)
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
        self.jobs.cancel();
        self.active_layer_ids.clear();
        self.active_vector_id = None;
    }

    /// Clear transient hover globe highlight (e.g. when closing the Right
    /// Context Drawer or switching modes) while preserving cached results and
    /// `picked_point` for reopening.
    pub(crate) fn clear_highlight(&mut self) -> bool {
        let had = self.highlight_draw.is_some();
        self.hovered_polygon_idx = None;
        self.rendered_highlight = None;
        self.highlight_draw = None;
        had
    }

    /// Clear results, hover state, and globe highlight (e.g. on workspace reset).
    pub(crate) fn clear(&mut self) -> bool {
        self.cancel_active();
        let had_result = self.result.is_some();
        let had_highlight = self.highlight_draw.is_some();
        self.result = None;
        self.result_layer_ids.clear();
        self.result_vector_id = None;
        self.last_error = None;
        self.hovered_polygon_idx = None;
        self.picked_point = None;
        self.rendered_highlight = None;
        self.highlight_draw = None;
        if had_result {
            self.result_gen = self.result_gen.saturating_add(1);
        }
        had_highlight
    }

    /// Cancel any active scan and clear cached results/highlights referencing
    /// a removed raster overlay `id` (covering both primary and secondary
    /// joined layers).
    pub(crate) fn invalidate_raster_layer(&mut self, id: LayerId) -> bool {
        let mut changed = false;
        if self.active_layer_ids.contains(&id) {
            self.cancel_active();
            changed = true;
        }
        if self.result_layer_ids.contains(&id) {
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
        let had_result = self.result.is_some();
        let had = had_result || self.highlight_draw.is_some();
        self.result = None;
        self.result_layer_ids.clear();
        self.result_vector_id = None;
        self.last_error = None;
        self.hovered_polygon_idx = None;
        self.rendered_highlight = None;
        self.highlight_draw = None;
        if had_result {
            self.result_gen = self.result_gen.saturating_add(1);
        }
        had
    }

    fn start_job(
        &mut self,
        layer_ids: Vec<LayerId>,
        vector_layer_id: Option<VectorLayerId>,
        layer_name: &str,
        picked_point: Option<GeoPoint>,
        cmd: AnalyticsCmd,
    ) {
        self.cancel_active();
        let mut unique_ids = Vec::with_capacity(layer_ids.len());
        for id in layer_ids {
            if !unique_ids.contains(&id) {
                unique_ids.push(id);
            }
        }
        self.active_layer_ids = unique_ids;
        self.active_vector_id = vector_layer_id;
        self.last_error = None;
        self.picked_point = picked_point;
        self.hovered_polygon_idx = None;
        self.rebuild_highlight_geometry();
        let initial_progress = AnalyticsProgress {
            completed_epochs: 0,
            total_epochs: 1,
            completed_chunks: 0,
            total_chunks: 1,
            current_label: layer_name.to_owned(),
        };
        if self.jobs.start(cmd, initial_progress).is_err() {
            self.active_layer_ids.clear();
            self.active_vector_id = None;
            self.last_error = Some("Analytics worker is unavailable".to_owned());
        }
    }

    /// Queue a 1D pixel time-series scan at `point`.
    pub(crate) fn start_pixel_series(
        &mut self,
        target: EvalLayerTarget<AnalyticsTargetKind>,
        point: GeoPoint,
        metric: AnalyticsMetric,
    ) {
        let layer_id = target.layer_id;
        let layer_name = target.layer_name.clone();
        self.start_job(
            vec![layer_id],
            None,
            &layer_name,
            Some(point),
            AnalyticsCmd::PixelSeries {
                target: Box::new(target),
                point,
                metric,
            },
        );
    }

    /// Queue a single-layer multi-polygon AOI zonal statistics / temporal series scan.
    pub(crate) fn start_zonal_series(
        &mut self,
        target: EvalLayerTarget<AnalyticsTargetKind>,
        vector_layer_id: VectorLayerId,
        aoi_name: String,
        table: Arc<FeatureTable>,
        weighting: WeightMode,
        metric: AnalyticsMetric,
    ) {
        self.start_zonal_join(
            ZonalPassSpec {
                target,
                metric,
                weighting,
            },
            Vec::new(),
            Vec::new(),
            vector_layer_id,
            aoi_name,
            table,
        );
    }

    /// Queue a multi-layer native-grid AOI zonal join (e.g., Forestry
    /// `DemMosaic` `CosLat` `SlopeDeg` + optical `Unweighted` `dNBR`), tracking
    /// all participating `LayerId`s for cancellation and removal invalidation.
    pub(crate) fn start_zonal_join(
        &mut self,
        primary: ZonalPassSpec,
        secondary_passes: Vec<ZonalPassSpec>,
        missing_secondary: Vec<MissingSecondaryMetric>,
        vector_layer_id: VectorLayerId,
        aoi_name: String,
        table: Arc<FeatureTable>,
    ) {
        let mut layer_ids: Vec<LayerId> =
            secondary_passes.iter().map(|p| p.target.layer_id).collect();
        layer_ids.push(primary.target.layer_id);
        let layer_name = primary.target.layer_name.clone();
        self.start_job(
            layer_ids,
            Some(vector_layer_id),
            &layer_name,
            None,
            AnalyticsCmd::ZonalSeries {
                primary: Box::new(primary),
                secondary_passes,
                missing_secondary,
                aoi_name,
                table,
            },
        );
    }

    /// Drain worker events without blocking. Returns `true` if visible state
    /// or globe highlight changed.
    pub(crate) fn poll(&mut self) -> bool {
        let poll = self.jobs.poll();
        if let Some((_job_id, outcome)) = poll.finished {
            let fin_layers = std::mem::take(&mut self.active_layer_ids);
            let fin_vector = self.active_vector_id.take();
            match outcome {
                Ok(res) => {
                    self.result_gen = self.result_gen.saturating_add(1);
                    self.result_layer_ids = fin_layers;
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
        }
        poll.changed
    }

    /// Update transient hovered polygon highlight from the Right Context
    /// Drawer chart/table. Returns `true` if globe vector highlight changed.
    pub(crate) fn set_hovered_polygon(&mut self, idx: Option<usize>) -> bool {
        if self.hovered_polygon_idx == idx {
            return false;
        }
        self.hovered_polygon_idx = idx;
        self.rebuild_highlight_geometry()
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
        // Keep `DrawVectorId::AnalyticsHighlight` strictly for transient
        // picked-point and hovered-polygon markers; selected-polygon
        // highlighting lives exclusively on `VectorManager::selected_feature`.
        let desired: Option<(RenderedHighlight, GeoJsonGeometry)> =
            if let Some(pt) = self.picked_point {
                Some((RenderedHighlight::Point(pt), GeoJsonGeometry::Point(pt)))
            } else if let Some(AnalyticsResult::Zonal(zonal)) = &self.result {
                self.hovered_polygon_idx
                    .and_then(|i| zonal.polygons.get(i))
                    .map(|p| {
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
            geometry_rev: self.highlight_rev,
            style_rev: 0,
            opacity: 1.0,
            fill_color: ANALYTICS_HIGHLIGHT_FILL,
            feature_fill_colors: None,
            line_color: ANALYTICS_HIGHLIGHT_LINE,
            stroke_width_px: 2.6,
            hatch_spacing_px: 0.0,
            mesh: Arc::new(mesh),
        });
        true
    }

    /// Phase 1 shutdown: cancel any active scan and close the command channel.
    pub(crate) fn begin_shutdown(&mut self) {
        self.jobs.begin_shutdown();
        self.active_layer_ids.clear();
        self.active_vector_id = None;
    }

    /// Phase 3 shutdown: deterministically join the analytics worker thread
    /// before `NetContext` (`tokio::Runtime`) and SQLite teardown.
    pub(crate) fn join(&mut self) {
        self.jobs.join();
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
