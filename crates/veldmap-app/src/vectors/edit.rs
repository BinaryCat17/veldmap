//! Lightweight non-topological boundary authoring (`VectorEditSession`) for
//! QGIS Companion workflows: polygon/line/point creation, handle-scoped vertex
//! drag rendered via transient [`DrawVectorId::EditOverlay`] (committed to
//! [`FeatureTable`]/[`VectorMesh`]/`rstar`/labels only on drag release),
//! midpoint insertion, vertex deletion, bounded Undo/Redo, simple attribute
//! editing, live Karney + planar area/perimeter, and `.gpkg`/`.geojson`
//! persistence honoring [`GpkgOverwriteSafety`] and read-only `.shp` routing.
//!
//! Strictly excluded from `crate::ui`, `crate::analytics`, and `crate::export`
//! (CI-enforced); `crate::ui` consumes only the plain presentation DTOs
//! ([`VectorEditorSummary`], [`ProjectedEditHandle`], etc.).

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use veldmap_core::geo::{
    AttributeType, AttributeValue, Camera, ColumnSchema, CrsSpec, DEFAULT_VECTOR_MAX_CHORD_DEG,
    FeatureTable, GeoJsonFeature, GeoJsonFeatureCollection, GeoJsonGeometry, GeoPoint,
    PlanarAreaWarning, Polygon, Ring, VectorMesh, WGS84, export_geojson_feature_collection,
    geodesic_geometry_area_m2, planar_geometry_area_m2, planar_polyline_length_m,
    polyline_length_m, ring_perimeter_and_area,
};
use veldmap_core::glam::DVec4;
use veldmap_storage::{
    GpkgOverwriteSafety, GpkgWriteOptions, inspect_gpkg_overwrite_safety, write_atomic_durable,
    write_gpkg,
};

use crate::render::{DrawVectorId, DrawVectorLayer};

use super::{FeatureRef, VectorFormatKind, VectorLayerId, VectorManager};

/// Maximum number of Undo/Redo snapshots retained per editing session.
pub(crate) const MAX_EDIT_UNDO_DEPTH: usize = 64;

/// Hit-test radius in logical screen points for interactive vertex/midpoint
/// handles during `ViewportToolMode::EditVector`.
pub(crate) const EDIT_HANDLE_HIT_RADIUS_PT: f32 = 10.0;

/// Active sub-tool inside the Boundary Editor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum VectorEditTool {
    /// Select a feature in the target layer, drag vertices, click midpoints to
    /// insert vertices, or select/delete vertices.
    #[default]
    SelectAndEdit,
    /// Click vertices on the globe to draw a new polygon feature.
    DrawPolygon,
    /// Click vertices on the globe to draw a new polyline feature.
    DrawLine,
    /// Click on the globe to place a new point feature.
    DrawPoint,
}

impl VectorEditTool {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::SelectAndEdit => "Select / Vertices",
            Self::DrawPolygon => "Draw Polygon",
            Self::DrawLine => "Draw Line",
            Self::DrawPoint => "Draw Point",
        }
    }
}

/// Save policy for the currently edited vector layer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum EditSavePolicy {
    /// Safe to overwrite the existing single-table `.gpkg` or `.geojson` in place.
    InPlaceAllowed {
        path: PathBuf,
        format: VectorFormatKind,
    },
    /// Must use `"Save As .gpkg / .geojson"` (unsaved new layer, built-in
    /// starter AOI, read-only `.shp`, or multi-table / QGIS-project `.gpkg`).
    RequireSaveAs { reason: String },
}

impl Default for EditSavePolicy {
    fn default() -> Self {
        Self::RequireSaveAs {
            reason: "New unsaved layer — save as .gpkg or .geojson.".to_owned(),
        }
    }
}

/// Live WGS84 Karney + source-CRS planar metrics for the active draft or
/// selected feature (recomputed during drag without mutating [`FeatureTable`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct EditGeometryMetrics {
    pub(crate) geometry_kind: &'static str,
    pub(crate) vertex_count: usize,
    pub(crate) geodesic_length_m: Option<f64>,
    pub(crate) planar_length_m: Option<f64>,
    pub(crate) geodesic_perimeter_m: Option<f64>,
    pub(crate) geodesic_area_m2: Option<f64>,
    pub(crate) planar_perimeter_m: Option<f64>,
    pub(crate) planar_area_m2: Option<f64>,
    pub(crate) planar_warning: Option<PlanarAreaWarning>,
    pub(crate) point_coords: Option<GeoPoint>,
}

/// Plain presentation DTO for one editable attribute column of the selected
/// feature.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct EditAttributeField {
    pub(crate) name: String,
    pub(crate) data_type: AttributeType,
    pub(crate) value: AttributeValue,
}

/// Kind of interactive screen-space handle projected over the globe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EditHandleKind {
    Vertex { vertex_index: usize },
    Midpoint { insert_after: usize },
}

/// Projected screen-space vertex or midpoint handle painted by presentation-only
/// `ui::hud` and hit-tested by `ViewportInteraction` for handle-scoped drag
/// capture.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ProjectedEditHandle {
    pub(crate) kind: EditHandleKind,
    pub(crate) screen_pos: [f32; 2],
    pub(crate) selected: bool,
    pub(crate) dragging: bool,
}

/// Plain presentation-only summary consumed by `crate::ui::vector_editor`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct VectorEditorSummary {
    pub(crate) active: bool,
    pub(crate) target_layer_id: Option<VectorLayerId>,
    pub(crate) target_layer_name: String,
    pub(crate) source_crs_label: String,
    pub(crate) is_dirty: bool,
    pub(crate) tool: VectorEditTool,
    pub(crate) save_policy: EditSavePolicy,
    pub(crate) feature_count: usize,
    pub(crate) has_polygons: bool,
    pub(crate) selected_row: Option<usize>,
    pub(crate) selected_feature_id: Option<String>,
    pub(crate) selected_feature_name: String,
    pub(crate) selected_attributes: Vec<EditAttributeField>,
    pub(crate) selected_vertex_count: usize,
    pub(crate) selected_vertex_index: Option<usize>,
    pub(crate) can_delete_selected_vertex: bool,
    pub(crate) draft_vertex_count: usize,
    pub(crate) can_finish_draft: bool,
    pub(crate) can_undo: bool,
    pub(crate) can_redo: bool,
    pub(crate) live_metrics: Option<EditGeometryMetrics>,
    pub(crate) notice: Option<String>,
}

#[derive(Clone, Debug)]
struct ActiveVertexDrag {
    row: usize,
    vertex_index: usize,
    working_geometry: GeoJsonGeometry,
    moved: bool,
}

#[derive(Clone, Debug)]
struct EditUndoEntry {
    table: Arc<FeatureTable>,
    selected_row: Option<usize>,
    state_rev: u64,
}

/// Dedicated non-topological vector boundary authoring session.
pub(crate) struct VectorEditSession {
    active: bool,
    target_layer_id: Option<VectorLayerId>,
    tool: VectorEditTool,
    selected_row: Option<usize>,
    selected_vertex_index: Option<usize>,
    draft_points: Vec<GeoPoint>,
    active_drag: Option<ActiveVertexDrag>,
    undo_stack: VecDeque<EditUndoEntry>,
    redo_stack: VecDeque<EditUndoEntry>,
    /// Monotonic state ID identifying the currently committed `FeatureTable`
    /// snapshot so Undo back to `saved_state_rev` cleanly clears `dirty`.
    current_state_rev: u64,
    /// Strictly monotonic allocator for new state IDs so branching after Undo
    /// never collides with a previously saved `saved_state_rev`.
    next_state_rev: u64,
    saved_state_rev: Option<u64>,
    overlay_rev: u64,
    cached_overlay: Option<DrawVectorLayer>,
    cached_save_policy: EditSavePolicy,
    notice: Option<String>,
}

impl Default for VectorEditSession {
    fn default() -> Self {
        Self {
            active: false,
            target_layer_id: None,
            tool: VectorEditTool::SelectAndEdit,
            selected_row: None,
            selected_vertex_index: None,
            draft_points: Vec::new(),
            active_drag: None,
            undo_stack: VecDeque::new(),
            redo_stack: VecDeque::new(),
            current_state_rev: 1,
            next_state_rev: 2,
            saved_state_rev: Some(1),
            overlay_rev: 1,
            cached_overlay: None,
            cached_save_policy: EditSavePolicy::default(),
            notice: None,
        }
    }
}

impl VectorEditSession {
    pub(crate) const fn is_active(&self) -> bool {
        self.active
    }

    pub(crate) const fn target_layer_id(&self) -> Option<VectorLayerId> {
        self.target_layer_id
    }

    pub(crate) const fn tool(&self) -> VectorEditTool {
        self.tool
    }

    pub(crate) const fn is_dragging_vertex(&self) -> bool {
        self.active_drag.is_some()
    }

    pub(crate) const fn overlay_rev(&self) -> u64 {
        self.overlay_rev
    }

    pub(crate) fn draw_overlay(&self) -> Option<DrawVectorLayer> {
        self.cached_overlay.clone()
    }

    pub(crate) fn set_notice(&mut self, msg: impl Into<String>) {
        self.notice = Some(msg.into());
    }

    /// Begin editing `layer_id` with `initial_tool`, inspecting save-safety
    /// policy (`.shp` read-only / `.gpkg` `sqlite_master` check / unsaved).
    pub(crate) fn start_editing(
        &mut self,
        layer_id: VectorLayerId,
        vectors: &VectorManager,
        initial_tool: VectorEditTool,
    ) {
        let switching_layer = self.target_layer_id != Some(layer_id);
        self.active = true;
        self.target_layer_id = Some(layer_id);
        self.tool = initial_tool;
        self.draft_points.clear();
        self.active_drag = None;
        self.selected_vertex_index = None;
        self.notice = None;

        if switching_layer {
            self.undo_stack.clear();
            self.redo_stack.clear();
            self.current_state_rev = 1;
            self.next_state_rev = 2;
            let already_dirty = vectors.is_layer_dirty(layer_id);
            self.saved_state_rev = (!already_dirty).then_some(1);
            self.selected_row = vectors
                .selected_feature()
                .filter(|f| f.layer_id == layer_id)
                .map(|f| f.row_index)
                .or_else(|| vectors.table(layer_id).filter(|t| !t.is_empty()).map(|_| 0));
        } else if let Some(row) = self.selected_row {
            let valid = vectors.table(layer_id).is_some_and(|t| row < t.len());
            if !valid {
                self.selected_row = None;
            }
        }

        self.refresh_save_policy(vectors);
        self.rebuild_overlay(vectors);
    }

    /// Exit interactive editing mode (preserving any unsaved dirty flag on the
    /// underlying [`super::VectorLayer`] so close/replace prompts still protect edits).
    pub(crate) fn stop_editing(&mut self) {
        self.active = false;
        self.draft_points.clear();
        self.active_drag = None;
        self.selected_vertex_index = None;
        self.cached_overlay = None;
        self.overlay_rev = self.overlay_rev.saturating_add(1);
    }

    /// Reset the editing session completely when the workspace or target layer
    /// is cleared/removed, preserving a strictly monotonic `overlay_rev` so
    /// `VectorRenderer`'s `(DrawVectorId::EditOverlay, geometry_rev)` cache
    /// never collides with stale GPU buffers.
    pub(crate) fn reset_all(&mut self) {
        let next_overlay_rev = self.overlay_rev.saturating_add(1);
        *self = Self::default();
        self.overlay_rev = next_overlay_rev;
    }

    /// Reconcile against `vectors` if the target layer was removed externally.
    pub(crate) fn on_layer_removed(&mut self, removed_id: VectorLayerId) {
        if self.target_layer_id == Some(removed_id) {
            self.reset_all();
        }
    }

    pub(crate) fn set_tool(&mut self, tool: VectorEditTool, vectors: &VectorManager) {
        if self.tool == tool {
            return;
        }
        self.tool = tool;
        self.draft_points.clear();
        self.active_drag = None;
        self.selected_vertex_index = None;
        self.notice = None;
        self.rebuild_overlay(vectors);
    }

    /// Select feature `row` inside the edited layer (syncing with globe
    /// highlight when `vectors` is available).
    pub(crate) fn select_feature(&mut self, row: Option<usize>, vectors: &mut VectorManager) {
        let Some(layer_id) = self.target_layer_id else {
            return;
        };
        let valid_row = row.filter(|&r| vectors.table(layer_id).is_some_and(|t| r < t.len()));
        self.selected_row = valid_row;
        self.selected_vertex_index = None;
        self.active_drag = None;
        let _ = vectors.select_feature(valid_row.map(|row_index| FeatureRef {
            layer_id,
            row_index,
        }));
        self.rebuild_overlay(vectors);
    }

    /// Refresh [`EditSavePolicy`] by inspecting the target layer's backing
    /// format, path, built-in status, and (for `.gpkg`) `sqlite_master` safety.
    pub(crate) fn refresh_save_policy(&mut self, vectors: &VectorManager) {
        let Some(layer_id) = self.target_layer_id else {
            self.cached_save_policy = EditSavePolicy::default();
            return;
        };
        let Some((path, format, builtin_aoi_id, _dirty, _name)) = vectors.layer_meta(layer_id)
        else {
            self.cached_save_policy = EditSavePolicy::default();
            return;
        };
        let layer_table_name = vectors
            .table(layer_id)
            .and_then(|t| t.layer_name().map(str::to_owned))
            .unwrap_or_else(|| "features".to_owned());

        self.cached_save_policy =
            evaluate_save_policy(&path, format, builtin_aoi_id.as_deref(), &layer_table_name);
    }

    /// Handle a primary click on the globe while `EditVector` mode is active.
    ///
    /// - In `DrawPoint`: immediately commits a new Point feature.
    /// - In `DrawPolygon` / `DrawLine`: appends a draft vertex and updates
    ///   transient [`DrawVectorId::EditOverlay`] + live metrics.
    /// - In `SelectAndEdit`: hit-tests active handles first (midpoint click
    ///   inserts vertex; vertex click selects vertex), otherwise hit-tests
    ///   features in the target layer via `rstar` to select a feature.
    pub(crate) fn handle_map_click(
        &mut self,
        point: GeoPoint,
        screen_pos: [f32; 2],
        tolerance_m: f64,
        handles: &[ProjectedEditHandle],
        vectors: &mut VectorManager,
    ) -> bool {
        if !self.active || !point.is_finite() {
            return false;
        }
        let Some(layer_id) = self.target_layer_id else {
            return false;
        };
        self.notice = None;

        match self.tool {
            VectorEditTool::DrawPoint => {
                let geom = GeoJsonGeometry::Point(point);
                if let Some(row) = self.commit_new_feature(layer_id, geom, vectors) {
                    self.selected_row = Some(row);
                    self.selected_vertex_index = Some(0);
                    let _ = vectors.select_feature(Some(FeatureRef {
                        layer_id,
                        row_index: row,
                    }));
                    self.rebuild_overlay(vectors);
                    return true;
                }
                false
            }
            VectorEditTool::DrawPolygon | VectorEditTool::DrawLine => {
                if self.draft_points.last().is_some_and(|prev| {
                    (prev.lat - point.lat).abs() < 1e-12 && (prev.lon - point.lon).abs() < 1e-12
                }) {
                    return false;
                }
                self.draft_points.push(point);
                self.rebuild_overlay(vectors);
                true
            }
            VectorEditTool::SelectAndEdit => {
                if let Some(hit) =
                    Self::hit_test_handle(handles, screen_pos, EDIT_HANDLE_HIT_RADIUS_PT)
                {
                    match hit {
                        EditHandleKind::Vertex { vertex_index } => {
                            self.selected_vertex_index = Some(vertex_index);
                            self.rebuild_overlay(vectors);
                            return true;
                        }
                        EditHandleKind::Midpoint { insert_after } => {
                            return self.insert_midpoint(insert_after, vectors);
                        }
                    }
                }
                // Otherwise select a feature inside the edited layer using `rstar`.
                let hit_row = vectors
                    .table(layer_id)
                    .and_then(|t| t.hit_test_first(point, tolerance_m));
                self.select_feature(hit_row, vectors);
                true
            }
        }
    }

    /// Commit the active polygon or polyline draft as a new feature in the
    /// edited layer, pushing an Undo snapshot.
    pub(crate) fn finish_draft(
        &mut self,
        vectors: &mut VectorManager,
    ) -> Result<Option<usize>, String> {
        let Some(layer_id) = self.target_layer_id else {
            return Ok(None);
        };
        let geom = match self.tool {
            VectorEditTool::DrawPolygon => {
                let pts = dedup_draft_points(&self.draft_points, true);
                if pts.len() < 3 {
                    return Err("A polygon requires at least 3 distinct vertices.".to_owned());
                }
                GeoJsonGeometry::Polygon(Polygon::new(Ring { points: pts }))
            }
            VectorEditTool::DrawLine => {
                let pts = dedup_draft_points(&self.draft_points, false);
                if pts.len() < 2 {
                    return Err("A polyline requires at least 2 distinct vertices.".to_owned());
                }
                GeoJsonGeometry::LineString(pts)
            }
            VectorEditTool::SelectAndEdit | VectorEditTool::DrawPoint => return Ok(None),
        };
        self.draft_points.clear();
        let row = self.commit_new_feature(layer_id, geom, vectors);
        if let Some(r) = row {
            self.selected_row = Some(r);
            self.selected_vertex_index = None;
            self.tool = VectorEditTool::SelectAndEdit;
            let _ = vectors.select_feature(Some(FeatureRef {
                layer_id,
                row_index: r,
            }));
        }
        self.rebuild_overlay(vectors);
        Ok(row)
    }

    /// Discard any uncommitted draft vertices.
    pub(crate) fn cancel_draft(&mut self, vectors: &VectorManager) {
        if !self.draft_points.is_empty() {
            self.draft_points.clear();
            self.rebuild_overlay(vectors);
        }
    }

    /// Project interactive vertex and edge-midpoint handles of the active
    /// feature onto logical viewport screen coordinates `[x_pt, y_pt]`.
    pub(crate) fn project_handles(
        &self,
        camera: &Camera,
        viewport_rect: [f32; 4],
        aspect: f64,
        vectors: &VectorManager,
    ) -> Vec<ProjectedEditHandle> {
        if !self.active || self.tool != VectorEditTool::SelectAndEdit {
            return Vec::new();
        }
        let Some(geom) = self.active_feature_geometry(vectors) else {
            return Vec::new();
        };
        let Some((ring_pts, is_closed)) = geometry_primary_points(&geom) else {
            return Vec::new();
        };
        if ring_pts.is_empty() {
            return Vec::new();
        }

        let [_, _, rect_w, rect_h] = viewport_rect;
        if !rect_w.is_finite()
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
        let dragging_vtx = self.active_drag.as_ref().map(|d| d.vertex_index);

        let mut handles = Vec::with_capacity(ring_pts.len() * 2);
        // Emit midpoints first (and vertices second) so vertices paint on top.
        if self.active_drag.is_none() && ring_pts.len() >= 2 {
            let seg_count = if is_closed {
                ring_pts.len()
            } else {
                ring_pts.len() - 1
            };
            for i in 0..seg_count {
                let a = ring_pts[i];
                let b = ring_pts[(i + 1) % ring_pts.len()];
                let mid = midpoint_geo(a, b);
                if let Some(pos) = project_geo_to_screen(mid, &vp, eye, viewport_rect) {
                    handles.push(ProjectedEditHandle {
                        kind: EditHandleKind::Midpoint { insert_after: i },
                        screen_pos: pos,
                        selected: false,
                        dragging: false,
                    });
                }
            }
        }

        for (idx, &pt) in ring_pts.iter().enumerate() {
            if let Some(pos) = project_geo_to_screen(pt, &vp, eye, viewport_rect) {
                handles.push(ProjectedEditHandle {
                    kind: EditHandleKind::Vertex { vertex_index: idx },
                    screen_pos: pos,
                    selected: self.selected_vertex_index == Some(idx),
                    dragging: dragging_vtx == Some(idx),
                });
            }
        }

        handles
    }

    /// Hit-test projected handles at `screen_pos` within `radius_pt`, giving
    /// vertices strict priority over midpoints.
    pub(crate) fn hit_test_handle(
        handles: &[ProjectedEditHandle],
        screen_pos: [f32; 2],
        radius_pt: f32,
    ) -> Option<EditHandleKind> {
        let r2 = radius_pt * radius_pt;
        let mut best_vertex: Option<(f32, EditHandleKind)> = None;
        let mut best_mid: Option<(f32, EditHandleKind)> = None;
        for h in handles {
            let dx = h.screen_pos[0] - screen_pos[0];
            let dy = h.screen_pos[1] - screen_pos[1];
            let d2 = dx * dx + dy * dy;
            if d2 > r2 {
                continue;
            }
            match h.kind {
                EditHandleKind::Vertex { .. } => {
                    if best_vertex.is_none_or(|(bd, _)| d2 < bd) {
                        best_vertex = Some((d2, h.kind));
                    }
                }
                EditHandleKind::Midpoint { .. } => {
                    if best_mid.is_none_or(|(bd, _)| d2 < bd) {
                        best_mid = Some((d2, h.kind));
                    }
                }
            }
        }
        best_vertex.or(best_mid).map(|(_, kind)| kind)
    }

    /// Begin a handle-scoped vertex drag (does NOT mutate `FeatureTable` until
    /// [`Self::finish_vertex_drag`]).
    pub(crate) fn begin_vertex_drag(
        &mut self,
        vertex_index: usize,
        vectors: &VectorManager,
    ) -> bool {
        if !self.active || self.tool != VectorEditTool::SelectAndEdit {
            return false;
        }
        let Some(layer_id) = self.target_layer_id else {
            return false;
        };
        let Some(row) = self.selected_row else {
            return false;
        };
        let Some(table) = vectors.table(layer_id) else {
            return false;
        };
        let Some(geom) = table.geometry(row).cloned() else {
            return false;
        };
        let Some((pts, _)) = geometry_primary_points(&geom) else {
            return false;
        };
        if vertex_index >= pts.len() {
            return false;
        }
        self.selected_vertex_index = Some(vertex_index);
        self.active_drag = Some(ActiveVertexDrag {
            row,
            vertex_index,
            working_geometry: geom,
            moved: false,
        });
        self.rebuild_overlay(vectors);
        true
    }

    /// Move the actively dragged vertex to `new_point`, updating ONLY the
    /// lightweight transient [`DrawVectorId::EditOverlay`] (zero `FeatureTable`,
    /// `VectorMesh`, `rstar`, or label rebuilds during 60–120 Hz drag).
    pub(crate) fn update_vertex_drag(
        &mut self,
        new_point: GeoPoint,
        vectors: &VectorManager,
    ) -> bool {
        if !new_point.is_finite() {
            return false;
        }
        let Some(drag) = self.active_drag.as_mut() else {
            return false;
        };
        if !set_geometry_primary_vertex(&mut drag.working_geometry, drag.vertex_index, new_point) {
            return false;
        }
        drag.moved = true;
        self.rebuild_overlay(vectors);
        true
    }

    /// Commit the completed vertex drag ONCE into `FeatureTable`, rebuilding
    /// `VectorMesh`, `rstar`, and labels on release and pushing an Undo entry.
    pub(crate) fn finish_vertex_drag(&mut self, vectors: &mut VectorManager) -> bool {
        let Some(drag) = self.active_drag.take() else {
            return false;
        };
        if !drag.moved {
            self.rebuild_overlay(vectors);
            return false;
        }
        let Some(layer_id) = self.target_layer_id else {
            self.rebuild_overlay(vectors);
            return false;
        };
        let committed = self.apply_table_mutation(layer_id, vectors, |table| {
            table
                .set_geometry(drag.row, Some(drag.working_geometry))
                .map_err(|e| e.to_string())
        });
        self.rebuild_overlay(vectors);
        committed.is_ok()
    }

    /// Abort an in-progress vertex drag without modifying `FeatureTable`.
    pub(crate) fn cancel_vertex_drag(&mut self, vectors: &VectorManager) {
        if self.active_drag.take().is_some() {
            self.rebuild_overlay(vectors);
        }
    }

    /// Insert a new vertex at the midpoint of segment `insert_after -> next`
    /// and select the newly inserted vertex.
    pub(crate) fn insert_midpoint(
        &mut self,
        insert_after: usize,
        vectors: &mut VectorManager,
    ) -> bool {
        let Some(layer_id) = self.target_layer_id else {
            return false;
        };
        let Some(row) = self.selected_row else {
            return false;
        };
        let Some(mut geom) = vectors
            .table(layer_id)
            .and_then(|t| t.geometry(row).cloned())
        else {
            return false;
        };
        let Some(inserted_idx) = insert_geometry_primary_midpoint(&mut geom, insert_after) else {
            return false;
        };
        if self
            .apply_table_mutation(layer_id, vectors, |table| {
                table
                    .set_geometry(row, Some(geom))
                    .map_err(|e| e.to_string())
            })
            .is_ok()
        {
            self.selected_vertex_index = Some(inserted_idx);
            self.rebuild_overlay(vectors);
            return true;
        }
        false
    }

    /// Delete the currently selected vertex, enforcing minimum valid ring/line
    /// vertex counts (`>= 3` for polygons, `>= 2` for lines).
    pub(crate) fn delete_selected_vertex(
        &mut self,
        vectors: &mut VectorManager,
    ) -> Result<bool, String> {
        let Some(layer_id) = self.target_layer_id else {
            return Ok(false);
        };
        let Some(row) = self.selected_row else {
            return Ok(false);
        };
        let Some(vtx_idx) = self.selected_vertex_index else {
            return Ok(false);
        };
        let Some(mut geom) = vectors
            .table(layer_id)
            .and_then(|t| t.geometry(row).cloned())
        else {
            return Ok(false);
        };
        let remaining = delete_geometry_primary_vertex(&mut geom, vtx_idx)?;
        self.apply_table_mutation(layer_id, vectors, |table| {
            table
                .set_geometry(row, Some(geom))
                .map_err(|e| e.to_string())
        })?;
        self.selected_vertex_index = (remaining > 0).then(|| vtx_idx.min(remaining - 1));
        self.rebuild_overlay(vectors);
        Ok(true)
    }

    /// Delete the currently selected feature row from the edited layer.
    pub(crate) fn delete_selected_feature(&mut self, vectors: &mut VectorManager) -> bool {
        let Some(layer_id) = self.target_layer_id else {
            return false;
        };
        let Some(row) = self.selected_row else {
            return false;
        };
        if self
            .apply_table_mutation(layer_id, vectors, |table| {
                table.remove_feature(row).map_err(|e| e.to_string())
            })
            .is_ok()
        {
            let new_len = vectors.table(layer_id).map_or(0, |t| t.len());
            self.selected_row = (new_len > 0).then(|| row.min(new_len - 1));
            self.selected_vertex_index = None;
            let _ = vectors.select_feature(self.selected_row.map(|row_index| FeatureRef {
                layer_id,
                row_index,
            }));
            self.rebuild_overlay(vectors);
            return true;
        }
        false
    }

    /// Update the display name of the selected feature (and keep a `"name"`
    /// text column synchronized if present).
    pub(crate) fn set_selected_feature_name(
        &mut self,
        name: String,
        vectors: &mut VectorManager,
    ) -> bool {
        let Some(layer_id) = self.target_layer_id else {
            return false;
        };
        let Some(row) = self.selected_row else {
            return false;
        };
        let trimmed = name.trim().to_owned();
        let current = vectors
            .table(layer_id)
            .and_then(|t| t.feature_name(row).map(str::to_owned))
            .unwrap_or_default();
        if current == trimmed {
            return false;
        }
        let next_name = (!trimmed.is_empty()).then_some(trimmed.clone());
        let ok = self
            .apply_table_mutation(layer_id, vectors, |table| {
                table
                    .set_feature_name(row, next_name)
                    .map_err(|e| e.to_string())?;
                if let Some(name_col) = find_text_name_column(table) {
                    let attr = if trimmed.is_empty() {
                        AttributeValue::Null
                    } else {
                        AttributeValue::Text(trimmed)
                    };
                    let _ = table.set_attribute(row, &name_col, attr);
                }
                Ok(())
            })
            .is_ok();
        if ok {
            self.rebuild_overlay(vectors);
        }
        ok
    }

    /// Update a typed attribute column value on the selected feature.
    pub(crate) fn set_selected_attribute(
        &mut self,
        column: &str,
        value: AttributeValue,
        vectors: &mut VectorManager,
    ) -> Result<bool, String> {
        let Some(layer_id) = self.target_layer_id else {
            return Ok(false);
        };
        let Some(row) = self.selected_row else {
            return Ok(false);
        };
        if vectors
            .table(layer_id)
            .and_then(|t| t.attribute(row, column))
            .is_some_and(|existing| existing == value)
        {
            return Ok(false);
        }
        let col_name = column.to_owned();
        let sync_name = col_name.eq_ignore_ascii_case("name")
            && vectors.table(layer_id).is_some_and(|t| {
                t.schema()
                    .iter()
                    .any(|c| c.name == col_name && c.data_type == AttributeType::Text)
            });
        let name_val = value.as_str().map(str::to_owned);
        self.apply_table_mutation(layer_id, vectors, |table| {
            table
                .set_attribute(row, &col_name, value)
                .map_err(|e| e.to_string())?;
            if sync_name {
                let _ = table.set_feature_name(row, name_val);
            }
            Ok(())
        })?;
        self.rebuild_overlay(vectors);
        Ok(true)
    }

    /// Add a new typed attribute column to the edited layer.
    pub(crate) fn add_column(
        &mut self,
        name: String,
        data_type: AttributeType,
        vectors: &mut VectorManager,
    ) -> Result<(), String> {
        let Some(layer_id) = self.target_layer_id else {
            return Err("No active vector layer selected for editing.".to_owned());
        };
        self.apply_table_mutation(layer_id, vectors, |table| {
            table
                .add_column(ColumnSchema::new(name, data_type))
                .map_err(|e| e.to_string())
        })?;
        self.rebuild_overlay(vectors);
        Ok(())
    }

    /// Undo the last committed mutation (or pop the last draft vertex if
    /// actively drawing).
    pub(crate) fn undo(&mut self, vectors: &mut VectorManager) -> bool {
        if !self.draft_points.is_empty() {
            self.draft_points.pop();
            self.rebuild_overlay(vectors);
            return true;
        }
        let Some(layer_id) = self.target_layer_id else {
            return false;
        };
        let Some(prev) = self.undo_stack.pop_back() else {
            return false;
        };
        let Some(current_table) = vectors.table(layer_id) else {
            return false;
        };
        if self.redo_stack.len() >= MAX_EDIT_UNDO_DEPTH {
            self.redo_stack.pop_front();
        }
        self.redo_stack.push_back(EditUndoEntry {
            table: current_table,
            selected_row: self.selected_row,
            state_rev: self.current_state_rev,
        });

        self.current_state_rev = prev.state_rev;
        let is_dirty = self.saved_state_rev != Some(self.current_state_rev);
        self.selected_row = prev.selected_row;
        self.selected_vertex_index = None;
        self.active_drag = None;
        let _ = vectors.replace_layer_table(layer_id, (*prev.table).clone(), is_dirty);
        let _ = vectors.select_feature(self.selected_row.map(|row_index| FeatureRef {
            layer_id,
            row_index,
        }));
        self.rebuild_overlay(vectors);
        true
    }

    /// Redo a previously undone mutation.
    pub(crate) fn redo(&mut self, vectors: &mut VectorManager) -> bool {
        let Some(layer_id) = self.target_layer_id else {
            return false;
        };
        let Some(next) = self.redo_stack.pop_back() else {
            return false;
        };
        let Some(current_table) = vectors.table(layer_id) else {
            return false;
        };
        if self.undo_stack.len() >= MAX_EDIT_UNDO_DEPTH {
            self.undo_stack.pop_front();
        }
        self.undo_stack.push_back(EditUndoEntry {
            table: current_table,
            selected_row: self.selected_row,
            state_rev: self.current_state_rev,
        });

        self.current_state_rev = next.state_rev;
        let is_dirty = self.saved_state_rev != Some(self.current_state_rev);
        self.selected_row = next.selected_row;
        self.selected_vertex_index = None;
        self.active_drag = None;
        let _ = vectors.replace_layer_table(layer_id, (*next.table).clone(), is_dirty);
        let _ = vectors.select_feature(self.selected_row.map(|row_index| FeatureRef {
            layer_id,
            row_index,
        }));
        self.rebuild_overlay(vectors);
        true
    }

    /// Save the edited layer in place (only permitted when [`EditSavePolicy`]
    /// is [`EditSavePolicy::InPlaceAllowed`]; `.gpkg` re-runs the
    /// `sqlite_master` overwrite guard before touching disk).
    pub(crate) fn save_in_place(&mut self, vectors: &mut VectorManager) -> Result<PathBuf, String> {
        self.refresh_save_policy(vectors);
        let (path, format) = match &self.cached_save_policy {
            EditSavePolicy::InPlaceAllowed { path, format } => (path.clone(), *format),
            EditSavePolicy::RequireSaveAs { reason } => return Err(reason.clone()),
        };
        let Some(layer_id) = self.target_layer_id else {
            return Err("No active vector layer selected for saving.".to_owned());
        };
        let Some(table) = vectors.table(layer_id) else {
            return Err("Target vector layer is no longer loaded.".to_owned());
        };
        write_table_to_path(&path, format, &table)?;
        self.mark_saved_to_path(layer_id, path.clone(), format, true, vectors);
        Ok(path)
    }

    /// Record that `layer_id` was durably saved to `path` (`format`), updating
    /// its backing path/format/save policy and clearing `dirty` + advancing
    /// [`Self::saved_state_rev`] when `clear_dirty` is `true` (if newer edits
    /// occurred while an async Save As dialog was open, `clear_dirty` is `false`
    /// so unsaved edits are never silently discarded).
    pub(crate) fn mark_saved_to_path(
        &mut self,
        layer_id: VectorLayerId,
        path: PathBuf,
        format: VectorFormatKind,
        clear_dirty: bool,
        vectors: &mut VectorManager,
    ) {
        let _ = vectors.mark_layer_saved(layer_id, path.clone(), format, clear_dirty);
        if self.target_layer_id == Some(layer_id) {
            self.saved_state_rev = clear_dirty.then_some(self.current_state_rev);
            self.refresh_save_policy(vectors);
            let display = crate::display_name_from_path(&path);
            self.notice = Some(if clear_dirty {
                format!("Saved {display} ({})", format.label())
            } else {
                format!(
                    "Saved {display} ({}), but newer unsaved edits remain.",
                    format.label()
                )
            });
        }
    }

    /// Build the presentation-only [`VectorEditorSummary`] DTO for `crate::ui`.
    pub(crate) fn summary(&self, vectors: &VectorManager) -> VectorEditorSummary {
        let Some(layer_id) = self.target_layer_id else {
            return VectorEditorSummary {
                active: self.active,
                target_layer_id: None,
                target_layer_name: String::new(),
                source_crs_label: "EPSG:4326 (WGS84)".to_owned(),
                is_dirty: false,
                tool: self.tool,
                save_policy: self.cached_save_policy.clone(),
                feature_count: 0,
                has_polygons: false,
                selected_row: None,
                selected_feature_id: None,
                selected_feature_name: String::new(),
                selected_attributes: Vec::new(),
                selected_vertex_count: 0,
                selected_vertex_index: None,
                can_delete_selected_vertex: false,
                draft_vertex_count: self.draft_points.len(),
                can_finish_draft: self.can_finish_draft(),
                can_undo: !self.undo_stack.is_empty() || !self.draft_points.is_empty(),
                can_redo: !self.redo_stack.is_empty(),
                live_metrics: None,
                notice: self.notice.clone(),
            };
        };

        let table = vectors.table(layer_id);
        let meta = vectors.layer_meta(layer_id);
        let (target_layer_name, is_dirty) = meta
            .map(|(_, _, _, dirty, name)| (name, dirty))
            .unwrap_or_default();
        let crs = table
            .as_ref()
            .map(|t| t.source_crs().clone())
            .unwrap_or_else(CrsSpec::wgs84);
        let source_crs_label = crs.label();
        let feature_count = table.as_ref().map_or(0, |t| t.len());
        let has_polygons = table.as_ref().is_some_and(|t| {
            t.geometries().iter().flatten().any(|g| {
                matches!(
                    g,
                    GeoJsonGeometry::Polygon(_) | GeoJsonGeometry::MultiPolygon(_)
                )
            })
        });

        let selected_row = self.selected_row.filter(|&r| r < feature_count);
        let selected_feature_id =
            selected_row.and_then(|r| table.as_ref()?.feature_id(r).map(str::to_owned));
        let selected_feature_name = selected_row
            .and_then(|r| table.as_ref()?.feature_name(r).map(str::to_owned))
            .unwrap_or_default();
        let selected_attributes = match (selected_row, table.as_ref()) {
            (Some(r), Some(t)) => t
                .schema()
                .iter()
                .enumerate()
                .map(|(col_idx, col)| EditAttributeField {
                    name: col.name.clone(),
                    data_type: col.data_type,
                    value: t
                        .column_by_index(col_idx)
                        .map_or(AttributeValue::Null, |c| c.get(r)),
                })
                .collect(),
            _ => Vec::new(),
        };

        let (selected_vertex_count, can_delete_selected_vertex) = if let Some(geom) =
            self.active_feature_geometry(vectors)
            && let Some((pts, is_closed)) = geometry_primary_points(&geom)
        {
            let min_allowed = if is_closed { 3 } else { 2 };
            let can_del = self.selected_vertex_index.is_some()
                && pts.len() > min_allowed
                && !matches!(geom, GeoJsonGeometry::Point(_));
            (pts.len(), can_del)
        } else {
            (0, false)
        };

        let live_metrics = self.compute_live_metrics(vectors, &crs);

        VectorEditorSummary {
            active: self.active,
            target_layer_id: Some(layer_id),
            target_layer_name,
            source_crs_label,
            is_dirty,
            tool: self.tool,
            save_policy: self.cached_save_policy.clone(),
            feature_count,
            has_polygons,
            selected_row,
            selected_feature_id,
            selected_feature_name,
            selected_attributes,
            selected_vertex_count,
            selected_vertex_index: self.selected_vertex_index,
            can_delete_selected_vertex,
            draft_vertex_count: self.draft_points.len(),
            can_finish_draft: self.can_finish_draft(),
            can_undo: !self.undo_stack.is_empty() || !self.draft_points.is_empty(),
            can_redo: !self.redo_stack.is_empty(),
            live_metrics,
            notice: self.notice.clone(),
        }
    }

    fn can_finish_draft(&self) -> bool {
        match self.tool {
            VectorEditTool::DrawPolygon => dedup_draft_points(&self.draft_points, true).len() >= 3,
            VectorEditTool::DrawLine => dedup_draft_points(&self.draft_points, false).len() >= 2,
            VectorEditTool::SelectAndEdit | VectorEditTool::DrawPoint => false,
        }
    }

    fn commit_new_feature(
        &mut self,
        layer_id: VectorLayerId,
        geometry: GeoJsonGeometry,
        vectors: &mut VectorManager,
    ) -> Option<usize> {
        let mut inserted_row = None;
        let res = self.apply_table_mutation(layer_id, vectors, |table| {
            let next_num = table.len() + 1;
            let default_name = match &geometry {
                GeoJsonGeometry::Polygon(_) | GeoJsonGeometry::MultiPolygon(_) => {
                    format!("Boundary #{next_num}")
                }
                GeoJsonGeometry::LineString(_) | GeoJsonGeometry::MultiLineString(_) => {
                    format!("Line #{next_num}")
                }
                GeoJsonGeometry::Point(_) | GeoJsonGeometry::MultiPoint(_) => {
                    format!("Point #{next_num}")
                }
            };
            let attrs = if let Some(name_col) = find_text_name_column(table) {
                vec![(name_col, AttributeValue::Text(default_name.clone()))]
            } else {
                Vec::new()
            };
            let row = table
                .push_feature(None, Some(default_name), Some(geometry), &attrs)
                .map_err(|e| e.to_string())?;
            inserted_row = Some(row);
            Ok(())
        });
        res.ok().and(inserted_row)
    }

    fn apply_table_mutation(
        &mut self,
        layer_id: VectorLayerId,
        vectors: &mut VectorManager,
        mutate_fn: impl FnOnce(&mut FeatureTable) -> Result<(), String>,
    ) -> Result<(), String> {
        let Some(prev_table) = vectors.table(layer_id) else {
            return Err("Target vector layer is no longer loaded.".to_owned());
        };
        let mut next_table = (*prev_table).clone();
        mutate_fn(&mut next_table)?;

        if self.undo_stack.len() >= MAX_EDIT_UNDO_DEPTH {
            self.undo_stack.pop_front();
        }
        self.undo_stack.push_back(EditUndoEntry {
            table: prev_table,
            selected_row: self.selected_row,
            state_rev: self.current_state_rev,
        });
        self.redo_stack.clear();
        self.current_state_rev = self.next_state_rev;
        self.next_state_rev = self.next_state_rev.saturating_add(1);
        let is_dirty = self.saved_state_rev != Some(self.current_state_rev);
        let _ = vectors.replace_layer_table(layer_id, next_table, is_dirty);
        Ok(())
    }

    fn active_feature_geometry(&self, vectors: &VectorManager) -> Option<GeoJsonGeometry> {
        if let Some(drag) = &self.active_drag {
            return Some(drag.working_geometry.clone());
        }
        let layer_id = self.target_layer_id?;
        let row = self.selected_row?;
        let table = vectors.table(layer_id)?;
        table.geometry(row).cloned()
    }

    fn compute_live_metrics(
        &self,
        vectors: &VectorManager,
        crs: &CrsSpec,
    ) -> Option<EditGeometryMetrics> {
        if !self.draft_points.is_empty() {
            return match self.tool {
                VectorEditTool::DrawPolygon => {
                    let pts = dedup_draft_points(&self.draft_points, true);
                    if pts.len() >= 3 {
                        let geom = GeoJsonGeometry::Polygon(Polygon::new(Ring { points: pts }));
                        Some(compute_geometry_metrics(&geom, crs))
                    } else {
                        Some(EditGeometryMetrics {
                            geometry_kind: "Polygon (draft)",
                            vertex_count: self.draft_points.len(),
                            geodesic_length_m: Some(polyline_length_m(&self.draft_points)),
                            planar_length_m: planar_polyline_length_m(&self.draft_points, crs),
                            geodesic_perimeter_m: None,
                            geodesic_area_m2: None,
                            planar_perimeter_m: None,
                            planar_area_m2: None,
                            planar_warning: None,
                            point_coords: None,
                        })
                    }
                }
                VectorEditTool::DrawLine => Some(EditGeometryMetrics {
                    geometry_kind: "LineString (draft)",
                    vertex_count: self.draft_points.len(),
                    geodesic_length_m: Some(polyline_length_m(&self.draft_points)),
                    planar_length_m: planar_polyline_length_m(&self.draft_points, crs),
                    geodesic_perimeter_m: None,
                    geodesic_area_m2: None,
                    planar_perimeter_m: None,
                    planar_area_m2: None,
                    planar_warning: None,
                    point_coords: None,
                }),
                _ => None,
            };
        }
        let geom = self.active_feature_geometry(vectors)?;
        Some(compute_geometry_metrics(&geom, crs))
    }

    fn rebuild_overlay(&mut self, vectors: &VectorManager) {
        self.overlay_rev = self.overlay_rev.saturating_add(1);
        if !self.active {
            self.cached_overlay = None;
            return;
        }
        let mut features = Vec::new();
        if !self.draft_points.is_empty() {
            match self.tool {
                VectorEditTool::DrawPolygon => {
                    if self.draft_points.len() >= 3 {
                        features.push(GeoJsonFeature::new(
                            None,
                            GeoJsonGeometry::Polygon(Polygon::new(Ring {
                                points: self.draft_points.clone(),
                            })),
                        ));
                    } else if self.draft_points.len() >= 2 {
                        features.push(GeoJsonFeature::new(
                            None,
                            GeoJsonGeometry::LineString(self.draft_points.clone()),
                        ));
                    }
                    features.push(GeoJsonFeature::new(
                        None,
                        GeoJsonGeometry::MultiPoint(self.draft_points.clone()),
                    ));
                }
                VectorEditTool::DrawLine => {
                    if self.draft_points.len() >= 2 {
                        features.push(GeoJsonFeature::new(
                            None,
                            GeoJsonGeometry::LineString(self.draft_points.clone()),
                        ));
                    }
                    features.push(GeoJsonFeature::new(
                        None,
                        GeoJsonGeometry::MultiPoint(self.draft_points.clone()),
                    ));
                }
                _ => {}
            }
        } else if let Some(drag) = &self.active_drag {
            features.push(GeoJsonFeature::new(None, drag.working_geometry.clone()));
            if let Some((pts, _)) = geometry_primary_points(&drag.working_geometry) {
                features.push(GeoJsonFeature::new(
                    None,
                    GeoJsonGeometry::MultiPoint(pts.to_vec()),
                ));
            }
        } else if let Some(geom) = self.active_feature_geometry(vectors) {
            features.push(GeoJsonFeature::new(None, geom.clone()));
            if let Some((pts, _)) = geometry_primary_points(&geom) {
                features.push(GeoJsonFeature::new(
                    None,
                    GeoJsonGeometry::MultiPoint(pts.to_vec()),
                ));
            }
        }

        if features.is_empty() {
            self.cached_overlay = None;
            return;
        }
        let fc = GeoJsonFeatureCollection { features };
        let mesh = Arc::new(VectorMesh::from_collection(
            &fc,
            DEFAULT_VECTOR_MAX_CHORD_DEG,
        ));
        self.cached_overlay = Some(DrawVectorLayer {
            id: DrawVectorId::EditOverlay,
            geometry_rev: self.overlay_rev,
            style_rev: 0,
            opacity: 1.0,
            fill_color: [0.16, 0.86, 0.56, 0.22],
            feature_fill_colors: None,
            line_color: [0.22, 0.96, 0.66, 0.98],
            stroke_width_px: 2.75,
            hatch_spacing_px: 0.0,
            mesh,
        });
    }
}

/// Evaluate whether a vector layer backed by `(path, format, builtin_aoi_id)`
/// may safely overwrite in place or must route to `"Save As .gpkg / .geojson"`.
pub(crate) fn evaluate_save_policy(
    path: &Path,
    format: VectorFormatKind,
    builtin_aoi_id: Option<&str>,
    target_layer_name: &str,
) -> EditSavePolicy {
    if builtin_aoi_id.is_some() || path.as_os_str().is_empty() {
        return EditSavePolicy::RequireSaveAs {
            reason: "Unsaved or built-in layer — use Save As (.gpkg or .geojson).".to_owned(),
        };
    }
    match format {
        VectorFormatKind::Shapefile => EditSavePolicy::RequireSaveAs {
            reason: "ESRI Shapefiles (.shp) are read-only — use Save As .gpkg or .geojson."
                .to_owned(),
        },
        VectorFormatKind::DrawnAoi => EditSavePolicy::RequireSaveAs {
            reason: "Drawn layer has no file on disk — use Save As .gpkg or .geojson.".to_owned(),
        },
        VectorFormatKind::GeoJson => EditSavePolicy::InPlaceAllowed {
            path: path.to_path_buf(),
            format: VectorFormatKind::GeoJson,
        },
        VectorFormatKind::GeoPackage => {
            match inspect_gpkg_overwrite_safety(path, target_layer_name) {
                Ok(GpkgOverwriteSafety::SafeNewFile | GpkgOverwriteSafety::SafeSingleTable) => {
                    EditSavePolicy::InPlaceAllowed {
                        path: path.to_path_buf(),
                        format: VectorFormatKind::GeoPackage,
                    }
                }
                Ok(GpkgOverwriteSafety::UnsafeRequireSaveAs { reason, .. }) => {
                    EditSavePolicy::RequireSaveAs { reason }
                }
                Err(err) => EditSavePolicy::RequireSaveAs {
                    reason: format!("Cannot verify GeoPackage safety ({err}); use Save As…"),
                },
            }
        }
    }
}

/// Write `table` durably to `path` as either OGC GeoPackage (`.gpkg`, enforcing
/// `sqlite_master` overwrite safety and OGC WKT1 Req 11) or RFC 7946 GeoJSON
/// (`.geojson`).
pub(crate) fn write_table_to_path(
    path: &Path,
    format: VectorFormatKind,
    table: &FeatureTable,
) -> Result<(), String> {
    match format {
        VectorFormatKind::GeoPackage => {
            let opts = GpkgWriteOptions {
                layer_name: table.layer_name().map(str::to_owned),
                description: "Authored with VeldMap".to_owned(),
                create_rtree: true,
            };
            write_gpkg(path, table, &opts)
                .map_err(|e| format!("failed to write GeoPackage '{}': {e}", path.display()))
        }
        VectorFormatKind::GeoJson | VectorFormatKind::DrawnAoi => {
            let fc = table.to_geojson();
            let payload = export_geojson_feature_collection(&fc);
            write_atomic_durable(path, payload.as_bytes())
                .map_err(|e| format!("failed to write GeoJSON '{}': {e}", path.display()))
        }
        VectorFormatKind::Shapefile => Err(
            "ESRI Shapefiles (.shp) are read-only; save as GeoPackage (.gpkg) or GeoJSON (.geojson)."
                .to_owned(),
        ),
    }
}

/// Compute WGS84 Karney + source-CRS planar metrics for any [`GeoJsonGeometry`].
pub(crate) fn compute_geometry_metrics(
    geom: &GeoJsonGeometry,
    crs: &CrsSpec,
) -> EditGeometryMetrics {
    match geom {
        GeoJsonGeometry::Point(p) => EditGeometryMetrics {
            geometry_kind: "Point",
            vertex_count: 1,
            geodesic_length_m: None,
            planar_length_m: None,
            geodesic_perimeter_m: None,
            geodesic_area_m2: None,
            planar_perimeter_m: None,
            planar_area_m2: None,
            planar_warning: None,
            point_coords: Some(*p),
        },
        GeoJsonGeometry::MultiPoint(pts) => EditGeometryMetrics {
            geometry_kind: "MultiPoint",
            vertex_count: pts.len(),
            geodesic_length_m: None,
            planar_length_m: None,
            geodesic_perimeter_m: None,
            geodesic_area_m2: None,
            planar_perimeter_m: None,
            planar_area_m2: None,
            planar_warning: None,
            point_coords: pts.first().copied(),
        },
        GeoJsonGeometry::LineString(pts) => EditGeometryMetrics {
            geometry_kind: "LineString",
            vertex_count: pts.len(),
            geodesic_length_m: Some(polyline_length_m(pts)),
            planar_length_m: planar_polyline_length_m(pts, crs),
            geodesic_perimeter_m: None,
            geodesic_area_m2: None,
            planar_perimeter_m: None,
            planar_area_m2: None,
            planar_warning: None,
            point_coords: None,
        },
        GeoJsonGeometry::MultiLineString(lines) => {
            let vtx: usize = lines.iter().map(Vec::len).sum();
            let geo_len: f64 = lines.iter().map(|l| polyline_length_m(l)).sum();
            let planar_len = if crs.linear_unit_to_metres().is_some() {
                lines.iter().try_fold(0.0_f64, |acc, l| {
                    Some(acc + planar_polyline_length_m(l, crs)?)
                })
            } else {
                None
            };
            EditGeometryMetrics {
                geometry_kind: "MultiLineString",
                vertex_count: vtx,
                geodesic_length_m: Some(geo_len),
                planar_length_m: planar_len,
                geodesic_perimeter_m: None,
                geodesic_area_m2: None,
                planar_perimeter_m: None,
                planar_area_m2: None,
                planar_warning: None,
                point_coords: None,
            }
        }
        GeoJsonGeometry::Polygon(poly) => {
            let ext = ring_perimeter_and_area(&poly.exterior.points);
            let geo_area = geodesic_geometry_area_m2(geom).unwrap_or(ext.area_m2);
            let planar = planar_geometry_area_m2(geom, crs);
            EditGeometryMetrics {
                geometry_kind: "Polygon",
                vertex_count: strip_closing_dup(&poly.exterior.points).len(),
                geodesic_length_m: None,
                planar_length_m: None,
                geodesic_perimeter_m: Some(ext.perimeter_m),
                geodesic_area_m2: Some(geo_area),
                planar_perimeter_m: planar.map(|p| p.perimeter_m),
                planar_area_m2: planar.map(|p| p.area_m2),
                planar_warning: planar.and_then(|p| p.warning),
                point_coords: None,
            }
        }
        GeoJsonGeometry::MultiPolygon(polys) => {
            let vtx: usize = polys
                .iter()
                .map(|p| strip_closing_dup(&p.exterior.points).len())
                .sum();
            let geo_perim: f64 = polys
                .iter()
                .map(|p| ring_perimeter_and_area(&p.exterior.points).perimeter_m)
                .sum();
            let geo_area = geodesic_geometry_area_m2(geom).unwrap_or(0.0);
            let planar = planar_geometry_area_m2(geom, crs);
            EditGeometryMetrics {
                geometry_kind: "MultiPolygon",
                vertex_count: vtx,
                geodesic_length_m: None,
                planar_length_m: None,
                geodesic_perimeter_m: Some(geo_perim),
                geodesic_area_m2: Some(geo_area),
                planar_perimeter_m: planar.map(|p| p.perimeter_m),
                planar_area_m2: planar.map(|p| p.area_m2),
                planar_warning: planar.and_then(|p| p.warning),
                point_coords: None,
            }
        }
    }
}

fn find_text_name_column(table: &FeatureTable) -> Option<String> {
    if let Some(col) = table
        .schema()
        .iter()
        .find(|c| c.name == "name" && c.data_type == AttributeType::Text)
    {
        return Some(col.name.clone());
    }
    table
        .schema()
        .iter()
        .find(|c| c.name.eq_ignore_ascii_case("name") && c.data_type == AttributeType::Text)
        .map(|c| c.name.clone())
}

#[inline]
fn same_geo_point(a: GeoPoint, b: GeoPoint) -> bool {
    (a.lat - b.lat).abs() < 1e-12 && (a.lon - b.lon).abs() < 1e-12
}

/// Strip redundant trailing closing vertex/vertices from a closed polygon ring
/// (as stored by RFC 7946 GeoJSON and Starter Site rectangles) so handles,
/// vertex counts, and mutators agree 1:1.
fn strip_closing_dup(mut pts: &[GeoPoint]) -> &[GeoPoint] {
    while pts.len() >= 2 && same_geo_point(pts[0], pts[pts.len() - 1]) {
        pts = &pts[..pts.len() - 1];
    }
    pts
}

fn pop_closing_dup(pts: &mut Vec<GeoPoint>) {
    while pts.len() >= 2 && same_geo_point(pts[0], pts[pts.len() - 1]) {
        pts.pop();
    }
}

fn dedup_draft_points(points: &[GeoPoint], closed_ring: bool) -> Vec<GeoPoint> {
    let mut out = Vec::with_capacity(points.len());
    for &pt in points {
        if !pt.is_finite() {
            continue;
        }
        if out.last().is_some_and(|&prev| same_geo_point(prev, pt)) {
            continue;
        }
        out.push(pt);
    }
    if closed_ring {
        pop_closing_dup(&mut out);
    }
    out
}

fn geometry_primary_points(geom: &GeoJsonGeometry) -> Option<(&[GeoPoint], bool)> {
    match geom {
        GeoJsonGeometry::Point(p) => Some((std::slice::from_ref(p), false)),
        GeoJsonGeometry::MultiPoint(pts) => Some((pts.as_slice(), false)),
        GeoJsonGeometry::LineString(pts) => Some((pts.as_slice(), false)),
        GeoJsonGeometry::MultiLineString(lines) => lines.first().map(|l| (l.as_slice(), false)),
        GeoJsonGeometry::Polygon(poly) => Some((strip_closing_dup(&poly.exterior.points), true)),
        GeoJsonGeometry::MultiPolygon(polys) => polys
            .first()
            .map(|p| (strip_closing_dup(&p.exterior.points), true)),
    }
}

fn geometry_primary_points_mut(geom: &mut GeoJsonGeometry) -> Option<(&mut Vec<GeoPoint>, bool)> {
    match geom {
        GeoJsonGeometry::MultiPoint(pts) => Some((pts, false)),
        GeoJsonGeometry::LineString(pts) => Some((pts, false)),
        GeoJsonGeometry::MultiLineString(lines) => lines.first_mut().map(|l| (l, false)),
        GeoJsonGeometry::Polygon(poly) => Some((&mut poly.exterior.points, true)),
        GeoJsonGeometry::MultiPolygon(polys) => {
            polys.first_mut().map(|p| (&mut p.exterior.points, true))
        }
        GeoJsonGeometry::Point(_) => None,
    }
}

fn set_geometry_primary_vertex(
    geom: &mut GeoJsonGeometry,
    vertex_index: usize,
    new_point: GeoPoint,
) -> bool {
    if let GeoJsonGeometry::Point(p) = geom {
        if vertex_index == 0 {
            *p = new_point;
            return true;
        }
        return false;
    }
    let Some((pts, is_closed)) = geometry_primary_points_mut(geom) else {
        return false;
    };
    if vertex_index >= pts.len() {
        return false;
    }
    let was_closed_dup = is_closed && pts.len() >= 2 && same_geo_point(pts[0], pts[pts.len() - 1]);
    pts[vertex_index] = new_point;
    if was_closed_dup {
        let last = pts.len() - 1;
        if vertex_index == 0 {
            pts[last] = new_point;
        } else if vertex_index == last {
            pts[0] = new_point;
        }
    }
    true
}

fn insert_geometry_primary_midpoint(
    geom: &mut GeoJsonGeometry,
    insert_after: usize,
) -> Option<usize> {
    let (pts, is_closed) = geometry_primary_points_mut(geom)?;
    if pts.len() < 2 {
        return None;
    }
    // Strip duplicate closing vertex on polygons before inserting so rings
    // stay normalized.
    if is_closed {
        pop_closing_dup(pts);
    }
    let seg_count = if is_closed { pts.len() } else { pts.len() - 1 };
    if insert_after >= seg_count {
        return None;
    }
    let a = pts[insert_after];
    let b = pts[(insert_after + 1) % pts.len()];
    let mid = midpoint_geo(a, b);
    let new_idx = insert_after + 1;
    pts.insert(new_idx, mid);
    Some(new_idx)
}

fn delete_geometry_primary_vertex(
    geom: &mut GeoJsonGeometry,
    vertex_index: usize,
) -> Result<usize, String> {
    if matches!(geom, GeoJsonGeometry::Point(_)) {
        return Err(
            "Cannot delete the sole vertex of a Point; delete the feature instead.".to_owned(),
        );
    }
    let Some((pts, is_closed)) = geometry_primary_points_mut(geom) else {
        return Err("Selected geometry has no editable vertices.".to_owned());
    };
    if is_closed {
        pop_closing_dup(pts);
    }
    let min_allowed = if is_closed { 3 } else { 2 };
    if pts.len() <= min_allowed {
        return Err(if is_closed {
            "A polygon ring must keep at least 3 vertices.".to_owned()
        } else {
            "A polyline must keep at least 2 vertices.".to_owned()
        });
    }
    if vertex_index >= pts.len() {
        return Err("Selected vertex index is out of range.".to_owned());
    }
    pts.remove(vertex_index);
    Ok(pts.len())
}

fn midpoint_geo(a: GeoPoint, b: GeoPoint) -> GeoPoint {
    // Antimeridian-safe midpoint in geographic degrees.
    let mut dlon = b.lon - a.lon;
    if dlon > 180.0 {
        dlon -= 360.0;
    } else if dlon < -180.0 {
        dlon += 360.0;
    }
    let lon = ((a.lon + dlon * 0.5 + 180.0).rem_euclid(360.0)) - 180.0;
    let lat = ((a.lat + b.lat) * 0.5).clamp(-90.0, 90.0);
    GeoPoint::new(lat, lon)
}

fn project_geo_to_screen(
    pt: GeoPoint,
    vp: &veldmap_core::glam::DMat4,
    eye: veldmap_core::glam::DVec3,
    viewport_rect: [f32; 4],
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
    if !(-1.05..=1.05).contains(&ndc_x)
        || !(-1.05..=1.05).contains(&ndc_y)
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
#[path = "edit_tests.rs"]
mod tests;
