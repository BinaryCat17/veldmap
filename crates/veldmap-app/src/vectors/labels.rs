//! Precomputed feature label anchors, camera projection, and screen-space
//! bounding-box de-collision producing plain presentation DTOs
//! ([`ProjectedVectorLabel`]) painted by `crate::ui::hud` via `egui::Painter`.

use std::collections::HashMap;

use veldmap_core::geo::{Camera, FeatureTable, GeoJsonGeometry, GeoPoint, Polygon, WGS84};
use veldmap_core::glam::{DMat4, DVec3, DVec4};

use super::style::{LABEL_COL_FEATURE_ID, LABEL_COL_FEATURE_NAME, VectorLabelStyle};

/// Maximum number of de-collided labels emitted per frame across all layers.
const MAX_VISIBLE_LABELS: usize = 160;

/// Maximum label characters displayed before appending an ellipsis.
const MAX_LABEL_CHARS: usize = 36;

/// Coarse screen-space spatial hash cell size (logical points) for O(1)
/// bounding-box collision checks.
const COLLISION_CELL_PT: f32 = 64.0;

/// Extra clearance margin (logical points) around each label pill so adjacent
/// labels never crowd or touch.
const LABEL_MARGIN_PT: f32 = 4.0;

/// Horizontal & vertical padding inside each painted label pill.
const LABEL_PAD_X_PT: f32 = 5.0;
const LABEL_PAD_Y_PT: f32 = 2.5;

/// Precomputed WGS84 ECEF label anchor point for a single feature row.
#[derive(Clone, Copy, Debug)]
pub(super) struct FeatureLabelAnchor {
    pub(super) ecef_m: DVec3,
    pub(super) normal: DVec3,
    /// Relative visual importance (larger polygons/polylines win de-collision).
    pub(super) priority: f64,
}

/// Plain screen-space label DTO emitted by [`super::VectorManager::project_labels`]
/// and painted by presentation-only `crate::ui::hud::paint_vector_labels`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ProjectedVectorLabel {
    pub(crate) text: String,
    /// Center position in logical egui viewport coordinates `(x_pt, y_pt)`.
    pub(crate) screen_pos: [f32; 2],
    /// Label font size in logical points.
    pub(crate) font_size_pt: f32,
    /// Layer accent color for subtle pill differentiation.
    pub(crate) accent_rgb: [u8; 3],
}

/// Borrowed per-layer input for [`project_and_decollide_labels`].
pub(super) struct LabelLayerInput<'a> {
    pub(super) table: &'a FeatureTable,
    pub(super) anchors: &'a [Option<FeatureLabelAnchor>],
    pub(super) label_style: &'a VectorLabelStyle,
    pub(super) accent_rgb: [u8; 3],
}

/// Precompute one ECEF label anchor per row of `table` (run off the UI thread
/// during vector file load so per-frame projection does zero geometry scans).
pub(super) fn compute_table_label_anchors(table: &FeatureTable) -> Vec<Option<FeatureLabelAnchor>> {
    table
        .geometries()
        .iter()
        .map(|opt| opt.as_ref().and_then(geometry_label_anchor))
        .collect()
}

fn geometry_label_anchor(geom: &GeoJsonGeometry) -> Option<FeatureLabelAnchor> {
    let (pt, priority) = match geom {
        GeoJsonGeometry::Point(p) => p.is_finite().then_some((*p, 0.0))?,
        GeoJsonGeometry::MultiPoint(pts) => {
            let p = pts.iter().copied().find(|p| p.is_finite())?;
            (p, 0.0)
        }
        GeoJsonGeometry::LineString(pts) => polyline_anchor(pts)?,
        GeoJsonGeometry::MultiLineString(lines) => lines
            .iter()
            .filter_map(|l| polyline_anchor(l))
            .max_by(|a, b| a.1.total_cmp(&b.1))?,
        GeoJsonGeometry::Polygon(poly) => polygon_anchor(poly)?,
        GeoJsonGeometry::MultiPolygon(polys) => polys
            .iter()
            .filter_map(polygon_anchor)
            .max_by(|a, b| a.1.total_cmp(&b.1))?,
    };
    let (ecef_m, normal) = WGS84.surface_ecef_and_normal(pt.lat, pt.lon);
    Some(FeatureLabelAnchor {
        ecef_m,
        normal,
        priority,
    })
}

fn polyline_anchor(pts: &[GeoPoint]) -> Option<(GeoPoint, f64)> {
    let finite: Vec<GeoPoint> = pts.iter().copied().filter(|p| p.is_finite()).collect();
    if finite.is_empty() {
        return None;
    }
    if finite.len() == 1 {
        return Some((finite[0], 0.0));
    }
    let mut total = 0.0;
    for w in finite.windows(2) {
        let dlon = normalize_lon(w[1].lon - w[0].lon);
        total += (w[1].lat - w[0].lat).hypot(dlon);
    }
    let half = total * 0.5;
    let mut acc = 0.0;
    for w in finite.windows(2) {
        let dlon = normalize_lon(w[1].lon - w[0].lon);
        let seg = (w[1].lat - w[0].lat).hypot(dlon);
        if acc + seg >= half && seg > 1e-12 {
            let t = ((half - acc) / seg).clamp(0.0, 1.0);
            let mid = GeoPoint::new(
                w[0].lat + (w[1].lat - w[0].lat) * t,
                normalize_lon(w[0].lon + dlon * t),
            );
            return Some((mid, total));
        }
        acc += seg;
    }
    Some((finite[finite.len() / 2], total))
}

fn polygon_anchor(poly: &Polygon) -> Option<(GeoPoint, f64)> {
    let pts = &poly.exterior.points;
    let finite: Vec<GeoPoint> = pts.iter().copied().filter(|p| p.is_finite()).collect();
    if finite.len() < 3 {
        return finite.first().copied().map(|p| (p, 0.0));
    }

    // Unwind longitudes relative to vertex 0 so antimeridian polygons stay coherent.
    let lon0 = finite[0].lon;
    let lat0 = finite[0].lat;
    let mut unwound: Vec<(f64, f64)> = Vec::with_capacity(finite.len());
    let mut min_x = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for &p in &finite {
        let mut dl = p.lon - lon0;
        if dl > 180.0 {
            dl -= 360.0;
        } else if dl < -180.0 {
            dl += 360.0;
        }
        let x = dl;
        let y = p.lat - lat0;
        min_x = min_x.min(x);
        max_x = max_x.max(x);
        min_y = min_y.min(y);
        max_y = max_y.max(y);
        unwound.push((x, y));
    }

    // Planar centroid via shoelace formula (shifted to vertex 0).
    let mut area2 = 0.0;
    let mut cx = 0.0;
    let mut cy = 0.0;
    let n = unwound.len();
    for i in 0..n {
        let (x0, y0) = unwound[i];
        let (x1, y1) = unwound[(i + 1) % n];
        let cross = x0 * y1 - x1 * y0;
        area2 += cross;
        cx += (x0 + x1) * cross;
        cy += (y0 + y1) * cross;
    }
    let priority = (area2.abs() * 0.5).max((max_x - min_x) * (max_y - min_y) * 1e-6);
    let candidate = if area2.abs() > 1e-15 {
        let lon = normalize_lon(lon0 + cx / (3.0 * area2));
        let lat = (lat0 + cy / (3.0 * area2)).clamp(-90.0, 90.0);
        GeoPoint::new(lat, lon)
    } else {
        GeoPoint::new(
            (lat0 + 0.5 * (min_y + max_y)).clamp(-90.0, 90.0),
            normalize_lon(lon0 + 0.5 * (min_x + max_x)),
        )
    };

    let geom = GeoJsonGeometry::Polygon(poly.clone());
    if geom.contains_point(candidate) {
        return Some((candidate, priority));
    }

    // Concave / holed polygon fallback: probe 5 horizontal scanlines across
    // the exterior bounding box and pick the midpoint of the widest interior
    // chord so labels never float inside holes or outside L-shaped parcels.
    let span_y = max_y - min_y;
    let span_x = max_x - min_x;
    if span_y > 1e-12 && span_x > 1e-12 {
        let mut best: Option<(GeoPoint, f64)> = None;
        for row_step in 1..=5 {
            let y = min_y + span_y * (f64::from(row_step) / 6.0);
            let lat = (lat0 + y).clamp(-90.0, 90.0);
            // Sample 11 evenly spaced points along this scanline and find the
            // longest contiguous interior run.
            let mut run_start: Option<u32> = None;
            for col_step in 0u32..=11 {
                let inside = if col_step < 11 {
                    let x = min_x + span_x * ((f64::from(col_step) + 0.5) / 11.0);
                    let pt = GeoPoint::new(lat, normalize_lon(lon0 + x));
                    geom.hit_test(pt, 0.0)
                } else {
                    false
                };
                match (run_start, inside) {
                    (None, true) => run_start = Some(col_step),
                    (Some(start), false) => {
                        let run_len = f64::from(col_step - start);
                        let mid_col = f64::from(start + col_step) * 0.5;
                        let mid_x = min_x + span_x * (mid_col / 11.0);
                        let mid_pt = GeoPoint::new(lat, normalize_lon(lon0 + mid_x));
                        if best.is_none_or(|(_, best_len)| run_len > best_len) {
                            best = Some((mid_pt, run_len));
                        }
                        run_start = None;
                    }
                    _ => {}
                }
            }
        }
        if let Some((pt, _)) = best {
            return Some((pt, priority));
        }
    }

    Some((candidate, priority))
}

#[inline]
fn normalize_lon(lon: f64) -> f64 {
    ((lon + 180.0).rem_euclid(360.0)) - 180.0
}

fn format_label_text(table: &FeatureTable, row: usize, column: &str) -> Option<String> {
    let raw = if column == LABEL_COL_FEATURE_ID {
        table.feature_id(row)?.to_owned()
    } else if column == LABEL_COL_FEATURE_NAME {
        table.feature_name(row)?.to_owned()
    } else {
        let val = table.attribute(row, column)?;
        if val.is_null() {
            return None;
        }
        val.format_display()
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.chars().count() > MAX_LABEL_CHARS {
        let mut out: String = trimmed.chars().take(MAX_LABEL_CHARS - 1).collect();
        out.push('…');
        Some(out)
    } else {
        Some(trimmed.to_owned())
    }
}

#[derive(Clone, Copy)]
struct ScreenBox {
    min_x: f32,
    min_y: f32,
    max_x: f32,
    max_y: f32,
}

impl ScreenBox {
    #[inline]
    fn overlaps(&self, other: &Self) -> bool {
        self.min_x < other.max_x
            && self.max_x > other.min_x
            && self.min_y < other.max_y
            && self.max_y > other.min_y
    }
}

struct CollisionGrid {
    boxes: Vec<ScreenBox>,
    cells: HashMap<(i32, i32), Vec<usize>>,
}

impl CollisionGrid {
    fn new() -> Self {
        Self {
            boxes: Vec::with_capacity(64),
            cells: HashMap::with_capacity(64),
        }
    }

    fn cell_range(b: ScreenBox) -> (i32, i32, i32, i32) {
        let inv = 1.0 / COLLISION_CELL_PT;
        (
            (b.min_x * inv).floor() as i32,
            (b.max_x * inv).floor() as i32,
            (b.min_y * inv).floor() as i32,
            (b.max_y * inv).floor() as i32,
        )
    }

    fn try_insert(&mut self, b: ScreenBox) -> bool {
        let (cx0, cx1, cy0, cy1) = Self::cell_range(b);
        for cy in cy0..=cy1 {
            for cx in cx0..=cx1 {
                if let Some(indices) = self.cells.get(&(cx, cy)) {
                    for &idx in indices {
                        if self.boxes[idx].overlaps(&b) {
                            return false;
                        }
                    }
                }
            }
        }
        let id = self.boxes.len();
        self.boxes.push(b);
        for cy in cy0..=cy1 {
            for cx in cx0..=cx1 {
                self.cells.entry((cx, cy)).or_default().push(id);
            }
        }
        true
    }
}

#[derive(Clone, Copy)]
struct CandidateLabel {
    layer_order: usize,
    priority: f64,
    row: usize,
    screen_pos: [f32; 2],
}

/// Project an ECEF surface point and outward normal onto
/// `viewport_rect = [left, top, width, height]` (logical points) using the same
/// horizon facing test (`normal · (-rel) <= 0.0`) as `vector.wgsl::fs_vector`.
///
/// `ndc_limit` bounds accepted `|ndc_x|` and `|ndc_y|` (`1.0` for labels;
/// `1.05` for slightly overscanned interactive edit handles).
pub(super) fn project_ecef_to_screen(
    ecef_m: DVec3,
    normal: DVec3,
    vp: &DMat4,
    eye: DVec3,
    viewport_rect: [f32; 4],
    ndc_limit: f64,
) -> Option<[f32; 2]> {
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

/// Project visible vector layer labels onto `viewport_rect = [left, top, width, height]`
/// (in logical points) with horizon clipping and greedy spatial-grid
/// bounding-box de-collision.
///
/// `layers` should be supplied in **top-to-bottom** priority order so topmost
/// visible layers win de-collision ties cleanly.
pub(super) fn project_and_decollide_labels(
    camera: &Camera,
    viewport_rect: [f32; 4],
    aspect: f64,
    layers: &[LabelLayerInput<'_>],
) -> Vec<ProjectedVectorLabel> {
    let [rect_left, rect_top, rect_w, rect_h] = viewport_rect;
    if layers.is_empty()
        || !rect_w.is_finite()
        || !rect_h.is_finite()
        || rect_w <= 16.0
        || rect_h <= 16.0
        || !aspect.is_finite()
        || aspect <= 0.0
    {
        return Vec::new();
    }

    let vp = camera.view_projection(aspect);
    let eye = camera.eye_ecef();
    let cam_height_m = camera.height_m();

    let mut candidates: Vec<CandidateLabel> = Vec::new();

    for (layer_order, layer) in layers.iter().enumerate() {
        if layer.label_style.column.is_none() {
            continue;
        }
        if let Some(max_h) = layer.label_style.max_camera_height_m
            && cam_height_m > max_h
        {
            continue;
        }

        for (row, anchor) in layer.anchors.iter().enumerate() {
            let Some(anchor) = anchor else {
                continue;
            };
            let Some(screen_pos) =
                project_ecef_to_screen(anchor.ecef_m, anchor.normal, &vp, eye, viewport_rect, 1.0)
            else {
                continue;
            };
            candidates.push(CandidateLabel {
                layer_order,
                priority: anchor.priority,
                row,
                screen_pos,
            });
        }
    }

    if candidates.is_empty() {
        return Vec::new();
    }

    // Topmost layer first, then largest feature importance descending, then
    // deterministic row order.
    candidates.sort_by(|a, b| {
        a.layer_order
            .cmp(&b.layer_order)
            .then_with(|| b.priority.total_cmp(&a.priority))
            .then_with(|| a.row.cmp(&b.row))
    });

    let mut grid = CollisionGrid::new();
    let mut placed = Vec::with_capacity(candidates.len().min(MAX_VISIBLE_LABELS));
    let rect_right = rect_left + rect_w;
    let rect_bottom = rect_top + rect_h;

    // Format label text lazily after sorting so dense cadastres stop allocating
    // strings once `MAX_VISIBLE_LABELS` have been placed.
    for cand in candidates {
        if placed.len() >= MAX_VISIBLE_LABELS {
            break;
        }
        let layer = &layers[cand.layer_order];
        let Some(column) = layer.label_style.column.as_deref() else {
            continue;
        };
        let Some(text) = format_label_text(layer.table, cand.row, column) else {
            continue;
        };
        let font_size_pt = layer.label_style.font_size_pt.clamp(9.0, 20.0);
        let char_count = text.chars().count().max(1) as f32;
        // Conservative proportional-font width estimate (~0.62 em/char).
        let text_w = char_count * font_size_pt * 0.62;
        let text_h = font_size_pt * 1.25;
        let half_w = text_w * 0.5 + LABEL_PAD_X_PT + LABEL_MARGIN_PT;
        let half_h = text_h * 0.5 + LABEL_PAD_Y_PT + LABEL_MARGIN_PT;

        let cx = cand.screen_pos[0];
        let cy = cand.screen_pos[1];
        // Skip labels whose core pill falls outside the viewport frame.
        if cx + half_w < rect_left
            || cx - half_w > rect_right
            || cy + half_h < rect_top
            || cy - half_h > rect_bottom
        {
            continue;
        }
        let bbox = ScreenBox {
            min_x: cx - half_w,
            min_y: cy - half_h,
            max_x: cx + half_w,
            max_y: cy + half_h,
        };
        if grid.try_insert(bbox) {
            placed.push(ProjectedVectorLabel {
                text,
                screen_pos: cand.screen_pos,
                font_size_pt,
                accent_rgb: layer.accent_rgb,
            });
        }
    }

    placed
}
