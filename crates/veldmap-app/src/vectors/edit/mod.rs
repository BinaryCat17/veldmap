//! Lightweight non-topological boundary authoring (`VectorEditSession`) for
//! QGIS Companion workflows: polygon/line/point creation, handle-scoped vertex
//! drag rendered via transient [`DrawVectorId::EditOverlay`] (committed to
//! [`FeatureTable`]/[`VectorMesh`]/`rstar`/labels only on drag release),
//! midpoint insertion, vertex deletion, bounded Undo/Redo, simple attribute
//! editing, live Karney + planar area/perimeter, and `.gpkg`/`.geojson`
//! persistence honoring `GpkgOverwriteSafety` and read-only `.shp` routing.
//!
//! Strictly excluded from `crate::ui`, `crate::analytics`, and `crate::export`
//! (CI-enforced); `crate::ui` consumes only the plain presentation DTOs
//! ([`VectorEditorSummary`], [`ProjectedEditHandle`], etc.).

mod geometry;
mod persistence;
mod types;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;

use veldmap_core::geo::{
    AttributeType, AttributeValue, Camera, ColumnSchema, CrsSpec, DEFAULT_VECTOR_MAX_CHORD_DEG,
    FeatureTable, GeoJsonFeature, GeoJsonFeatureCollection, GeoJsonGeometry, GeoPoint, Polygon,
    Ring, VectorMesh, planar_polyline_length_m, polyline_length_m,
};

use crate::render::{DrawVectorId, DrawVectorLayer};

use super::{FeatureRef, VectorFormatKind, VectorLayerId, VectorManager};

use self::geometry::{
    compute_geometry_metrics, dedup_draft_points, delete_geometry_primary_vertex,
    geometry_primary_points, insert_geometry_primary_midpoint, midpoint_geo, project_geo_to_screen,
    set_geometry_primary_vertex,
};
use self::persistence::evaluate_save_policy;

pub(crate) use self::persistence::write_table_to_path;
pub(crate) use self::types::{
    EDIT_HANDLE_HIT_RADIUS_PT, EDIT_SNAP_CLOSE_RADIUS_PT, EditAttributeField, EditGeometryMetrics,
    EditHandleKind, EditSavePolicy, MAX_EDIT_UNDO_DEPTH, ProjectedEditHandle, VectorEditTool,
    VectorEditorSummary,
};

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
    /// format, path, and (for `.gpkg`) `sqlite_master` safety.
    pub(crate) fn refresh_save_policy(&mut self, vectors: &VectorManager) {
        let Some(layer_id) = self.target_layer_id else {
            self.cached_save_policy = EditSavePolicy::default();
            return;
        };
        let Some((path, format, _dirty, _name)) = vectors.layer_meta(layer_id) else {
            self.cached_save_policy = EditSavePolicy::default();
            return;
        };
        let layer_table_name = vectors
            .table(layer_id)
            .and_then(|t| t.layer_name().map(str::to_owned))
            .unwrap_or_else(|| "features".to_owned());

        self.cached_save_policy = evaluate_save_policy(&path, format, &layer_table_name);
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
                if self.tool == VectorEditTool::DrawPolygon
                    && self.draft_points.len() >= 3
                    && Self::hit_test_snap_close(handles, screen_pos, EDIT_SNAP_CLOSE_RADIUS_PT)
                {
                    return self.finish_draft(vectors).is_ok();
                }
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
                        EditHandleKind::DraftCloseAnchor => {}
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
    /// edited layer, optionally appending `final_point` first when a
    /// double-click landed on a brand-new final vertex not yet added by the
    /// first click.
    pub(crate) fn finish_draft_with_point(
        &mut self,
        final_point: Option<GeoPoint>,
        vectors: &mut VectorManager,
    ) -> Result<Option<usize>, String> {
        if self.target_layer_id.is_none() {
            return Ok(None);
        }
        if matches!(
            self.tool,
            VectorEditTool::DrawPolygon | VectorEditTool::DrawLine
        ) && let Some(pt) = final_point
            && pt.is_finite()
            && !self.draft_points.last().is_some_and(|prev| {
                (prev.lat - pt.lat).abs() < 1e-12 && (prev.lon - pt.lon).abs() < 1e-12
            })
        {
            self.draft_points.push(pt);
        }
        self.finish_draft(vectors)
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
    /// feature (or the first-vertex snap-to-close anchor while drafting a
    /// polygon with `>= 3` vertices) onto logical viewport screen coordinates
    /// `[x_pt, y_pt]`.
    pub(crate) fn project_handles(
        &self,
        camera: &Camera,
        viewport_rect: [f32; 4],
        aspect: f64,
        vectors: &VectorManager,
    ) -> Vec<ProjectedEditHandle> {
        if !self.active {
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

        if self.tool == VectorEditTool::DrawPolygon {
            if self.draft_points.len() >= 3
                && let Some(first_pt) = self.draft_points.first().copied()
                && let Some(pos) = project_geo_to_screen(first_pt, &vp, eye, viewport_rect)
            {
                return vec![ProjectedEditHandle {
                    kind: EditHandleKind::DraftCloseAnchor,
                    screen_pos: pos,
                    selected: false,
                    dragging: false,
                }];
            }
            return Vec::new();
        }

        if self.tool != VectorEditTool::SelectAndEdit {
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
                EditHandleKind::DraftCloseAnchor => {}
            }
        }
        best_vertex.or(best_mid).map(|(_, kind)| kind)
    }

    /// Return `true` when `screen_pos` lies within `radius_pt` logical points
    /// of a projected [`EditHandleKind::DraftCloseAnchor`] handle.
    pub(crate) fn hit_test_snap_close(
        handles: &[ProjectedEditHandle],
        screen_pos: [f32; 2],
        radius_pt: f32,
    ) -> bool {
        let r2 = radius_pt * radius_pt;
        handles.iter().any(|h| {
            if h.kind != EditHandleKind::DraftCloseAnchor {
                return false;
            }
            let dx = h.screen_pos[0] - screen_pos[0];
            let dy = h.screen_pos[1] - screen_pos[1];
            dx * dx + dy * dy <= r2
        })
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
        self.step_history(true, vectors)
    }

    /// Redo a previously undone mutation.
    pub(crate) fn redo(&mut self, vectors: &mut VectorManager) -> bool {
        self.step_history(false, vectors)
    }

    fn step_history(&mut self, is_undo: bool, vectors: &mut VectorManager) -> bool {
        let Some(layer_id) = self.target_layer_id else {
            return false;
        };
        let (src, dst) = if is_undo {
            (&mut self.undo_stack, &mut self.redo_stack)
        } else {
            (&mut self.redo_stack, &mut self.undo_stack)
        };
        let Some(entry) = src.pop_back() else {
            return false;
        };
        let Some(current_table) = vectors.table(layer_id) else {
            return false;
        };
        if dst.len() >= MAX_EDIT_UNDO_DEPTH {
            dst.pop_front();
        }
        dst.push_back(EditUndoEntry {
            table: current_table,
            selected_row: self.selected_row,
            state_rev: self.current_state_rev,
        });

        self.current_state_rev = entry.state_rev;
        let is_dirty = self.saved_state_rev != Some(self.current_state_rev);
        self.selected_row = entry.selected_row;
        self.selected_vertex_index = None;
        self.active_drag = None;
        let _ = vectors.replace_layer_table(layer_id, (*entry.table).clone(), is_dirty);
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
            let display = crate::format::display_name_from_path(&path);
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
            .map(|(_, _, dirty, name)| (name, dirty))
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

#[cfg(test)]
#[path = "../edit_tests.rs"]
mod tests;
