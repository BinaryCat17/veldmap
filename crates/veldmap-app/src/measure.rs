//! Interactive geodesic measurement domain state (`MeasureSession`): placed
//! vertices, cached WGS84 Karney metrics, RFC 7946 GeoJSON export, and Pass-2
//! draped [`DrawVectorLayer`] generation.
//!
//! Kept outside `ui/` so UI modules remain strictly presentation-only and
//! `veldmap-app` needs zero direct `serde_json` dependency.

use std::sync::Arc;

use veldmap_core::geo::{
    Camera, DEFAULT_VECTOR_MAX_CHORD_DEG, GeoJsonFeature, GeoJsonFeatureCollection,
    GeoJsonGeometry, GeoPoint, GeodesicPolygonMeasurement, Polygon, Ring, VectorMesh, WGS84,
    export_geojson_feature_collection, polyline_length_m, ring_perimeter_and_area,
};
use veldmap_core::glam::{DMat4, DVec3, DVec4};

use crate::format;
use crate::render::{DrawVectorId, DrawVectorLayer};

/// Minimum projected screen length (logical points) required for a completed
/// measurement segment before painting an inline midpoint distance badge so
/// short segments never crowd.
pub(crate) const MIN_SEGMENT_LABEL_SCREEN_LEN_PT: f32 = 48.0;

/// Minimum projected screen distance (logical points) from the last placed
/// vertex to the cursor before painting the live dashed rubber-band segment.
const MIN_RUBBER_BAND_SCREEN_LEN_PT: f32 = 6.0;

/// Display unit system for geodesic measurement readouts and live segment
/// badges.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum MeasureUnitSystem {
    /// Metres, kilometres, square metres, hectares, and square kilometres.
    #[default]
    Metric,
    /// Feet, miles, square feet, acres, and square miles.
    Imperial,
}

impl MeasureUnitSystem {
    pub(crate) fn format_distance(self, metres: f64) -> String {
        match self {
            Self::Metric => format::format_distance_m(metres),
            Self::Imperial => format::format_distance_imperial(metres),
        }
    }

    pub(crate) fn format_area(self, area_m2: f64) -> String {
        match self {
            Self::Metric => format::format_area_m2(area_m2),
            Self::Imperial => format::format_area_imperial(area_m2),
        }
    }
}

/// Screen-space midpoint distance label for one completed measurement segment.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ProjectedMeasureSegmentLabel {
    pub(crate) screen_pos: [f32; 2],
    pub(crate) text: String,
}

/// Screen-space live dashed rubber-band segment from the last placed vertex to
/// the active globe cursor position.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ProjectedMeasureRubberBand {
    pub(crate) from_screen: [f32; 2],
    pub(crate) to_screen: [f32; 2],
    /// Optional dashed closing edge back to vertex 0 in `Area` mode (`>= 2` vertices).
    pub(crate) close_to_screen: Option<[f32; 2]>,
    pub(crate) badge_pos: [f32; 2],
    pub(crate) label: String,
}

/// Presentation-only projected screen-space overlay DTO painted over the globe
/// by `crate::ui::hud::paint_measure_overlay`.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct ProjectedMeasureOverlay {
    pub(crate) vertices: Vec<[f32; 2]>,
    pub(crate) segment_labels: Vec<ProjectedMeasureSegmentLabel>,
    pub(crate) rubber_band: Option<ProjectedMeasureRubberBand>,
}

/// Active geodesic measurement mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum MeasureMode {
    #[default]
    Off,
    Distance,
    Area,
}

/// Cached exact WGS84 Karney metrics updated only when measurement vertices or
/// mode change (never recomputed on 60–120 Hz UI frames).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct MeasureMetrics {
    pub(crate) length_m: f64,
    pub(crate) polygon: GeodesicPolygonMeasurement,
}

impl Default for MeasureMetrics {
    fn default() -> Self {
        Self {
            length_m: 0.0,
            polygon: GeodesicPolygonMeasurement {
                perimeter_m: 0.0,
                area_m2: 0.0,
            },
        }
    }
}

/// Presentation-only summary of [`MeasureSession`] state passed to
/// `ui::measure` so the UI panel never depends directly on [`MeasureSession`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct MeasureSummary {
    pub(crate) active: bool,
    pub(crate) mode: MeasureMode,
    pub(crate) units: MeasureUnitSystem,
    pub(crate) point_count: usize,
    pub(crate) metrics: Option<MeasureMetrics>,
}

/// Interactive geodesic measurement session owning vertices, cached Karney
/// metrics, and the derived Pass-2 high-contrast [`DrawVectorLayer`] pair
/// (dark outer casing underneath bright high-contrast core).
pub(crate) struct MeasureSession {
    mode: MeasureMode,
    last_active_mode: MeasureMode,
    units: MeasureUnitSystem,
    points: Vec<GeoPoint>,
    rev: u64,
    metrics: MeasureMetrics,
    cached_casing: Option<DrawVectorLayer>,
    cached_draw: Option<DrawVectorLayer>,
}

impl Default for MeasureSession {
    fn default() -> Self {
        Self {
            mode: MeasureMode::Off,
            last_active_mode: MeasureMode::Distance,
            units: MeasureUnitSystem::Metric,
            points: Vec::new(),
            rev: 1,
            metrics: MeasureMetrics::default(),
            cached_casing: None,
            cached_draw: None,
        }
    }
}

impl MeasureSession {
    pub(crate) const fn is_active(&self) -> bool {
        !matches!(self.mode, MeasureMode::Off)
    }

    pub(crate) fn summary(&self) -> MeasureSummary {
        MeasureSummary {
            active: self.is_active(),
            mode: self.mode,
            units: self.units,
            point_count: self.points.len(),
            metrics: (!self.points.is_empty()).then_some(self.metrics),
        }
    }

    #[cfg(test)]
    pub(crate) const fn units(&self) -> MeasureUnitSystem {
        self.units
    }

    pub(crate) fn set_units(&mut self, units: MeasureUnitSystem) {
        self.units = units;
    }

    #[cfg(test)]
    pub(crate) const fn mode(&self) -> MeasureMode {
        self.mode
    }

    #[cfg(test)]
    pub(crate) fn points(&self) -> &[GeoPoint] {
        &self.points
    }

    #[cfg(test)]
    pub(crate) const fn metrics(&self) -> MeasureMetrics {
        self.metrics
    }

    pub(crate) const fn rev(&self) -> u64 {
        self.rev
    }

    pub(crate) fn toggle(&mut self) {
        if self.is_active() {
            self.last_active_mode = self.mode;
            self.mode = MeasureMode::Off;
        } else {
            self.mode = match self.last_active_mode {
                MeasureMode::Area => MeasureMode::Area,
                _ => MeasureMode::Distance,
            };
        }
        self.rebuild_mesh();
    }

    pub(crate) fn set_mode(&mut self, mode: MeasureMode) {
        if self.mode == mode {
            return;
        }
        if mode != MeasureMode::Off {
            self.last_active_mode = mode;
        }
        self.mode = mode;
        self.rebuild_mesh();
    }

    pub(crate) fn add_point(&mut self, pt: GeoPoint) {
        if !(pt.lat.is_finite() && pt.lon.is_finite()) {
            return;
        }
        self.points.push(pt);
        self.rebuild_mesh();
    }

    pub(crate) fn undo(&mut self) {
        if self.points.pop().is_some() {
            self.rebuild_mesh();
        }
    }

    pub(crate) fn clear(&mut self) {
        self.points.clear();
        self.rebuild_mesh();
    }

    #[cfg(test)]
    pub(crate) fn draw_layer(&self) -> Option<DrawVectorLayer> {
        self.cached_draw.clone()
    }

    /// Push both dark outer casing (`4.5 pt`) and bright inner core (`2.0 pt`)
    /// measurement layers into `out` so lines stay high-contrast over snow,
    /// bright NDVI, and dark basemaps.
    pub(crate) fn push_draw_layers(&self, out: &mut Vec<DrawVectorLayer>) {
        if let Some(casing) = &self.cached_casing {
            out.push(casing.clone());
        }
        if let Some(core) = &self.cached_draw {
            out.push(core.clone());
        }
    }

    /// Project placed measurement vertices, per-segment midpoint distance
    /// labels (for segments `>= 48 pt` long on screen), and the live dashed
    /// cursor rubber-band into logical viewport coordinates.
    pub(crate) fn project_overlay(
        &self,
        camera: &Camera,
        viewport_rect: [f32; 4],
        aspect: f64,
        cursor_geo: Option<(f64, f64)>,
        cursor_screen: Option<[f32; 2]>,
    ) -> ProjectedMeasureOverlay {
        let [_, _, rect_w, rect_h] = viewport_rect;
        if !self.is_active()
            || self.points.is_empty()
            || !rect_w.is_finite()
            || !rect_h.is_finite()
            || rect_w <= 16.0
            || rect_h <= 16.0
            || !aspect.is_finite()
            || aspect <= 0.0
        {
            return ProjectedMeasureOverlay::default();
        }

        let vp = camera.view_projection(aspect);
        let eye = camera.eye_ecef();
        let projected: Vec<Option<[f32; 2]>> = self
            .points
            .iter()
            .map(|&pt| project_geopoint(pt, &vp, eye, viewport_rect, 1.05))
            .collect();

        let vertices: Vec<[f32; 2]> = projected.iter().flatten().copied().collect();
        let mut segment_labels = Vec::new();
        let mut push_segment = |idx_a: usize, idx_b: usize| {
            let (Some(p0), Some(p1)) = (projected[idx_a], projected[idx_b]) else {
                return;
            };
            let screen_len = (p1[0] - p0[0]).hypot(p1[1] - p0[1]);
            if screen_len < MIN_SEGMENT_LABEL_SCREEN_LEN_PT {
                return;
            }
            let dist_m = polyline_length_m(&[self.points[idx_a], self.points[idx_b]]);
            if !dist_m.is_finite() || dist_m <= 0.0 {
                return;
            }
            segment_labels.push(ProjectedMeasureSegmentLabel {
                screen_pos: [(p0[0] + p1[0]) * 0.5, (p0[1] + p1[1]) * 0.5],
                text: self.units.format_distance(dist_m),
            });
        };

        for idx in 0..self.points.len().saturating_sub(1) {
            push_segment(idx, idx + 1);
        }
        if self.mode == MeasureMode::Area && self.points.len() >= 3 {
            push_segment(self.points.len() - 1, 0);
        }

        let rubber_band = if let (Some(last_pt), Some(from_screen), Some((clat, clon)), Some(to)) = (
            self.points.last().copied(),
            projected.last().copied().flatten(),
            cursor_geo,
            cursor_screen,
        ) && clat.is_finite()
            && clon.is_finite()
            && to[0].is_finite()
            && to[1].is_finite()
        {
            let screen_len = (to[0] - from_screen[0]).hypot(to[1] - from_screen[1]);
            if screen_len >= MIN_RUBBER_BAND_SCREEN_LEN_PT {
                let dist_m = polyline_length_m(&[last_pt, GeoPoint::new(clat, clon)]);
                let close_to_screen = (self.mode == MeasureMode::Area && self.points.len() >= 2)
                    .then(|| projected.first().copied().flatten())
                    .flatten();
                let badge_pos = [
                    (from_screen[0] + to[0]) * 0.5,
                    (from_screen[1] + to[1]) * 0.5 - 12.0,
                ];
                Some(ProjectedMeasureRubberBand {
                    from_screen,
                    to_screen: to,
                    close_to_screen,
                    badge_pos,
                    label: self.units.format_distance(dist_m),
                })
            } else {
                None
            }
        } else {
            None
        };

        ProjectedMeasureOverlay {
            vertices,
            segment_labels,
            rubber_band,
        }
    }

    /// Build an RFC 7946 [`GeoJsonFeatureCollection`] representing the active
    /// measurement feature along with exact Karney metric properties.
    fn to_geojson_collection(&self) -> Option<GeoJsonFeatureCollection> {
        if self.points.is_empty() {
            return None;
        }
        let feature = match self.mode {
            MeasureMode::Area if self.points.len() >= 3 => GeoJsonFeature::new(
                Some("VeldMap Measurement".to_owned()),
                GeoJsonGeometry::Polygon(Polygon::new(Ring {
                    points: self.points.clone(),
                })),
            )
            .with_string_prop("measurement_type", "area")
            .with_f64_prop("perimeter_m", self.metrics.polygon.perimeter_m)
            .with_f64_prop("area_m2", self.metrics.polygon.area_m2),
            _ if self.points.len() >= 2 => GeoJsonFeature::new(
                Some("VeldMap Measurement".to_owned()),
                GeoJsonGeometry::LineString(self.points.clone()),
            )
            .with_string_prop("measurement_type", "distance")
            .with_f64_prop("length_m", self.metrics.length_m),
            _ => GeoJsonFeature::new(
                Some("VeldMap Measurement".to_owned()),
                GeoJsonGeometry::Point(self.points[0]),
            )
            .with_string_prop("measurement_type", "point"),
        };

        Some(GeoJsonFeatureCollection {
            features: vec![feature],
        })
    }

    /// Return the active Area measurement as a [`GeoJsonGeometry::Polygon`]
    /// when in [`MeasureMode::Area`] with at least 3 distinct vertices
    /// (suitable for promoting directly into a Cloud / STAC search AOI).
    pub(crate) fn polygon_geometry(&self) -> Option<GeoJsonGeometry> {
        if self.mode != MeasureMode::Area {
            return None;
        }
        let mut deduped: Vec<GeoPoint> = Vec::with_capacity(self.points.len());
        for &pt in &self.points {
            if !pt.lat.is_finite() || !pt.lon.is_finite() {
                continue;
            }
            if deduped.last().is_some_and(|prev| {
                (prev.lat - pt.lat).abs() < 1e-12 && (prev.lon - pt.lon).abs() < 1e-12
            }) {
                continue;
            }
            deduped.push(pt);
        }
        if deduped.len() >= 2
            && (deduped[0].lat - deduped[deduped.len() - 1].lat).abs() < 1e-12
            && (deduped[0].lon - deduped[deduped.len() - 1].lon).abs() < 1e-12
        {
            deduped.pop();
        }
        (deduped.len() >= 3)
            .then(|| GeoJsonGeometry::Polygon(Polygon::new(Ring { points: deduped })))
    }

    /// Serialize the current measurement feature as RFC 7946 GeoJSON.
    pub(crate) fn export_geojson_string(&self) -> Option<String> {
        self.to_geojson_collection()
            .as_ref()
            .map(export_geojson_feature_collection)
    }

    fn recompute_metrics(&mut self) {
        self.metrics = MeasureMetrics {
            length_m: polyline_length_m(&self.points),
            polygon: if self.points.len() >= 3 {
                ring_perimeter_and_area(&self.points)
            } else {
                GeodesicPolygonMeasurement {
                    perimeter_m: 0.0,
                    area_m2: 0.0,
                }
            },
        };
    }

    fn rebuild_mesh(&mut self) {
        self.rev = self.rev.saturating_add(1);
        self.recompute_metrics();
        if self.mode == MeasureMode::Off || self.points.is_empty() {
            self.cached_casing = None;
            self.cached_draw = None;
            return;
        }
        let Some(mut fc) = self.to_geojson_collection() else {
            self.cached_casing = None;
            self.cached_draw = None;
            return;
        };
        // Also emit explicit point markers for every placed vertex so the very
        // first click and all polyline/polygon vertices are clearly visible
        // even in captured PNG snapshots.
        if self.points.len() >= 2 {
            fc.features.push(GeoJsonFeature::new(
                None,
                GeoJsonGeometry::MultiPoint(self.points.clone()),
            ));
        }
        let mesh = Arc::new(VectorMesh::from_collection(
            &fc,
            DEFAULT_VECTOR_MAX_CHORD_DEG,
        ));
        // Dark charcoal outer casing (`rgba(10, 14, 20, 0.88)`, `4.5 pt`) +
        // soft cyan polygon fill underneath bright cyan/white `2.0 pt` core.
        self.cached_casing = Some(DrawVectorLayer {
            id: DrawVectorId::MeasurementCasing,
            geometry_rev: self.rev,
            style_rev: 0,
            opacity: 1.0,
            fill_color: [0.16, 0.84, 0.96, 0.16],
            feature_fill_colors: None,
            line_color: [10.0 / 255.0, 14.0 / 255.0, 20.0 / 255.0, 0.88],
            stroke_width_px: 4.5,
            hatch_spacing_px: 0.0,
            mesh: Arc::clone(&mesh),
        });
        self.cached_draw = Some(DrawVectorLayer {
            id: DrawVectorId::Measurement,
            geometry_rev: self.rev,
            style_rev: 0,
            opacity: 1.0,
            fill_color: [0.0, 0.0, 0.0, 0.0],
            feature_fill_colors: None,
            line_color: [0.90, 0.99, 1.0, 1.0],
            stroke_width_px: 2.0,
            hatch_spacing_px: 0.0,
            mesh,
        });
    }
}

fn project_geopoint(
    pt: GeoPoint,
    vp: &DMat4,
    eye: DVec3,
    viewport_rect: [f32; 4],
    ndc_limit: f64,
) -> Option<[f32; 2]> {
    if !pt.is_finite() {
        return None;
    }
    let (ecef_m, normal) = WGS84.surface_ecef_and_normal(pt.lat, pt.lon);
    let rel = ecef_m - eye;
    if normal.dot(-rel) <= 0.0 {
        return None;
    }
    let clip = *vp * DVec4::new(rel.x, rel.y, rel.z, 1.0);
    if !clip.w.is_finite() || clip.w <= 1e-4 {
        return None;
    }
    let inv_w = 1.0 / clip.w;
    let ndc_x = clip.x * inv_w;
    let ndc_y = clip.y * inv_w;
    let ndc_z = clip.z * inv_w;
    if !(-ndc_limit..=ndc_limit).contains(&ndc_x)
        || !(-ndc_limit..=ndc_limit).contains(&ndc_y)
        || !(0.0..=1.0).contains(&ndc_z)
    {
        return None;
    }
    let [rect_left, rect_top, rect_w, rect_h] = viewport_rect;
    let x_pt = rect_left + ((ndc_x + 1.0) * 0.5) as f32 * rect_w;
    let y_pt = rect_top + ((1.0 - ndc_y) * 0.5) as f32 * rect_h;
    (x_pt.is_finite() && y_pt.is_finite()).then_some([x_pt, y_pt])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measure_session_caches_karney_metrics_and_exports_rfc7946_geojson() {
        let mut s = MeasureSession::default();
        assert!(!s.is_active());
        assert!(!s.summary().active);
        assert!(s.summary().metrics.is_none());
        s.toggle();
        assert_eq!(s.mode(), MeasureMode::Distance);
        assert!(s.summary().active);

        s.add_point(GeoPoint::new(0.0, 0.0));
        s.add_point(GeoPoint::new(0.0, 1.0));
        assert_eq!(s.summary().point_count, 2);
        assert!(s.summary().metrics.is_some());
        assert!(s.metrics().length_m > 110_000.0 && s.metrics().length_m < 112_000.0);
        assert_eq!(
            s.draw_layer().expect("draw layer").id,
            DrawVectorId::Measurement
        );
        let dist_json = s.export_geojson_string().expect("distance geojson");
        assert!(dist_json.contains(r#""measurement_type": "distance""#));
        assert!(dist_json.contains(r#""length_m""#));

        s.set_mode(MeasureMode::Area);
        s.add_point(GeoPoint::new(1.0, 1.0));
        assert!(s.metrics().polygon.area_m2 > 6.0e9);
        assert!(matches!(
            s.polygon_geometry(),
            Some(GeoJsonGeometry::Polygon(_))
        ));
        let area_json = s.export_geojson_string().expect("area geojson");
        // Repeated identical clicks must NOT form a degenerate 3-vertex polygon.
        let mut degen = MeasureSession::default();
        degen.set_mode(MeasureMode::Area);
        for _ in 0..4 {
            degen.add_point(GeoPoint::new(10.0, 20.0));
        }
        assert!(degen.polygon_geometry().is_none());
        assert!(area_json.contains(r#""measurement_type": "area""#));
        assert!(area_json.contains(r#""area_m2""#));
        assert!(area_json.contains(r#""perimeter_m""#));

        // Toggling off and back on restores the last active mode (Area).
        s.toggle();
        assert!(!s.is_active());
        assert!(s.draw_layer().is_none());
        s.toggle();
        assert_eq!(s.mode(), MeasureMode::Area);
        assert!(s.draw_layer().is_some());

        s.undo();
        assert_eq!(s.points().len(), 2);
        s.clear();
        assert!(s.draw_layer().is_none());
    }

    #[test]
    fn measure_high_contrast_casing_units_rubber_band_and_segment_label_thresholds() {
        let mut s = MeasureSession::default();
        s.set_mode(MeasureMode::Distance);
        assert_eq!(s.units(), MeasureUnitSystem::Metric);

        // Place two vertices ~11 km apart near the equator, viewed from ~20 km so
        // the segment spans well over 48 pt on an 800×800 viewport.
        let p0 = GeoPoint::new(0.0, 0.0);
        let p1 = GeoPoint::new(0.0, 0.08);
        let p2 = GeoPoint::new(0.0, 0.081); // short ~111 m segment (< 48 pt!)
        s.add_point(p0);
        s.add_point(p1);
        s.add_point(p2);

        // Dual high-contrast vector layers: dark charcoal outer casing (4.5 pt) + bright core (2.0 pt).
        let mut layers = Vec::new();
        s.push_draw_layers(&mut layers);
        assert_eq!(layers.len(), 2);
        assert_eq!(layers[0].id, DrawVectorId::MeasurementCasing);
        assert!((layers[0].stroke_width_px - 4.5).abs() < 1e-3);
        assert!(layers[0].line_color[0] < 0.1 && layers[0].line_color[3] > 0.8);
        assert_eq!(layers[1].id, DrawVectorId::Measurement);
        assert!((layers[1].stroke_width_px - 2.0).abs() < 1e-3);
        assert!(layers[1].line_color[0] > 0.85 && layers[1].line_color[2] > 0.95);

        let cam = Camera::at(0.0, 0.04, 20_000.0);
        let vp_rect = [0.0_f32, 0.0, 800.0, 800.0];
        let metric_overlay = s.project_overlay(
            &cam,
            vp_rect,
            1.0,
            Some((0.03, 0.081)),
            Some([620.0, 260.0]),
        );
        assert_eq!(metric_overlay.vertices.len(), 3);
        // Long first segment gets a label; tiny second segment (< 48 pt) is omitted to prevent crowding.
        assert_eq!(metric_overlay.segment_labels.len(), 1);
        assert!(
            metric_overlay.segment_labels[0].text.ends_with(" km"),
            "metric segment label must use km, got {:?}",
            metric_overlay.segment_labels[0].text
        );
        let rb_metric = metric_overlay
            .rubber_band
            .expect("live rubber-band must appear with active cursor");
        assert!(
            rb_metric.label.ends_with(" km"),
            "metric rubber-band must use km, got {:?}",
            rb_metric.label
        );

        // Switching to Imperial updates summary, segment labels, and rubber-band to mi/ft/ac.
        s.set_units(MeasureUnitSystem::Imperial);
        assert_eq!(s.summary().units, MeasureUnitSystem::Imperial);
        let imp_overlay = s.project_overlay(
            &cam,
            vp_rect,
            1.0,
            Some((0.03, 0.081)),
            Some([620.0, 260.0]),
        );
        assert_eq!(imp_overlay.segment_labels.len(), 1);
        assert!(
            imp_overlay.segment_labels[0].text.ends_with(" mi"),
            "imperial segment label must use mi, got {:?}",
            imp_overlay.segment_labels[0].text
        );
        let rb_imp = imp_overlay
            .rubber_band
            .expect("imperial live rubber-band must appear");
        assert!(
            rb_imp.label.ends_with(" mi"),
            "imperial rubber-band must use mi, got {:?}",
            rb_imp.label
        );
    }
}
