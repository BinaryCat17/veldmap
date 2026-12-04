//! Plain presentation DTOs and constants for the Boundary Editor
//! (`crate::ui::vector_editor` and `crate::ui::hud`).

use std::path::PathBuf;

use veldmap_core::geo::{AttributeType, AttributeValue, GeoPoint, PlanarAreaWarning};

use crate::vectors::{VectorFormatKind, VectorLayerId};

/// Maximum number of Undo/Redo snapshots retained per editing session.
pub(crate) const MAX_EDIT_UNDO_DEPTH: usize = 64;

/// Hit-test radius in logical screen points for interactive vertex/midpoint
/// handles during `ViewportToolMode::EditVector`.
pub(crate) const EDIT_HANDLE_HIT_RADIUS_PT: f32 = 10.0;

/// Snap-to-close radius in logical screen points for clicking the first vertex
/// (`draft_points[0]`) to finish a drawn polygon with `>= 3` vertices.
pub(crate) const EDIT_SNAP_CLOSE_RADIUS_PT: f32 = 12.0;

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
/// selected feature (recomputed during drag without mutating `FeatureTable`).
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
    Vertex {
        vertex_index: usize,
    },
    Midpoint {
        insert_after: usize,
    },
    /// First vertex of an in-progress `DrawPolygon` draft with `>= 3` vertices
    /// enabling click-to-close snapping within [`EDIT_SNAP_CLOSE_RADIUS_PT`].
    DraftCloseAnchor,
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
