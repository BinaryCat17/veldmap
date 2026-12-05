//! Multi-format vector overlay and lightweight non-topological boundary
//! authoring subsystem ([`VectorManager`], [`VectorEditSession`]) supporting
//! GeoJSON (`.geojson`/`.json`), OGC GeoPackage (`.gpkg` R/W with QGIS R-Tree
//! triggers, `sqlite_master` overwrite guard, and OGC WKT1 Req 11 SRS), and
//! read-only ESRI Shapefile (`.shp`) backed by [`FeatureTable`] + 3D
//! unit-sphere `rstar` hit-testing, `< 1 ms` per-feature GPU restyling, and
//! screen-space projected de-collided labels.

mod edit;
mod labels;
mod loader;
mod style;
mod table_view;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use veldmap_core::geo::{
    AttributeType, Camera, ColumnSchema, CrsSpec, DEFAULT_VECTOR_MAX_CHORD_DEG, FeatureTable,
    FeatureTableBuilder, FootprintBounds, GeoJsonFeature, GeoJsonFeatureCollection,
    GeoJsonGeometry, PlanarPolygonMeasurement, VectorMesh, VectorMeshTruncation,
    export_geojson_feature_collection, parse_geojson,
};
use veldmap_core::sync::{CancelToken, Wakeup};

use crate::clamp_opacity;
use crate::format::display_name_from_path;
use crate::render::{DrawVectorId, DrawVectorLayer};
use crate::worker::SingleThreadWorker;

pub(crate) use edit::{
    EDIT_HANDLE_HIT_RADIUS_PT, EDIT_SNAP_CLOSE_RADIUS_PT, EditHandleKind, EditSavePolicy,
    ProjectedEditHandle, VectorEditSession, VectorEditTool, VectorEditorSummary,
    write_table_to_path,
};
#[cfg(test)]
pub(crate) use edit::{EditAttributeField, EditGeometryMetrics};
pub(crate) use labels::ProjectedVectorLabel;
pub(crate) use loader::{VectorFormatKind, is_vector_path};
pub(crate) use style::{
    LABEL_COL_FEATURE_ID, LABEL_COL_FEATURE_NAME, VectorColumnInfo, VectorFillMode, VectorStyle,
};
#[cfg(test)]
pub(crate) use style::{VectorCategoryRule, VectorLabelStyle};
#[cfg(test)]
pub(crate) use table_view::ParcelTableRow;
pub(crate) use table_view::ParcelTableView;

use labels::{
    FeatureLabelAnchor, LabelLayerInput, compute_table_label_anchors, project_and_decollide_labels,
};
use loader::{LoadedVectorData, load_vector_file};
use style::evaluate_feature_fill_colors;
use table_view::{FeatureAreaEntry, compute_table_areas};

/// Lightweight presentation-only option for a selectable polygon AOI vector layer
/// (shared by Analytics zonal statistics and Float32 GeoTIFF export).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PolygonAoiOption {
    pub(crate) id: VectorLayerId,
    pub(crate) name: String,
    pub(crate) polygon_count: usize,
}

/// Unique identifier for a loaded vector layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct VectorLayerId(u64);

#[cfg(test)]
impl VectorLayerId {
    pub(crate) const fn from_raw_for_test(raw: u64) -> Self {
        Self(raw)
    }
}

/// Typed infallible edit operation applied to a single vector layer via
/// [`VectorManager::edit`].
#[derive(Clone, Debug)]
pub(crate) enum VectorEdit {
    SetVisible(bool),
    SetOpacity(f32),
    SetOutlineOnly(bool),
    SetStyle(VectorStyle),
    Remove,
}

/// Read-only summary of a vector layer rendered in the Layer List UI.
#[derive(Clone, Debug)]
pub(crate) struct VectorLayerSummary {
    pub(crate) id: VectorLayerId,
    pub(crate) name: String,
    pub(crate) path: PathBuf,
    pub(crate) format: VectorFormatKind,
    pub(crate) source_crs_label: Option<String>,
    pub(crate) datum_warning: Option<String>,
    pub(crate) is_web_mercator: bool,
    pub(crate) visible: bool,
    pub(crate) opacity: f32,
    pub(crate) outline_only: bool,
    pub(crate) style: VectorStyle,
    pub(crate) columns: Vec<VectorColumnInfo>,
    pub(crate) feature_count: usize,
    pub(crate) triangle_count: usize,
    pub(crate) line_segment_count: usize,
    pub(crate) point_count: usize,
    pub(crate) truncated: VectorMeshTruncation,
    pub(crate) footprint: Option<FootprintBounds>,
    pub(crate) has_polygons: bool,
    pub(crate) is_dirty: bool,
    pub(crate) color_rgb: [u8; 3],
}

/// Stable reference to one feature row inside a loaded vector layer (used by
/// unified Click-to-Inspect selection and bi-directional Inspector row
/// binding).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct FeatureRef {
    pub(crate) layer_id: VectorLayerId,
    pub(crate) row_index: usize,
}

/// Maximum number of features serialized inline for a `DrawnAoi` draft.
pub(crate) const MAX_INLINE_DRAFT_FEATURES: usize = 256;

/// Maximum serialized RFC 7946 GeoJSON byte length for an inline `DrawnAoi`
/// draft (`256 KiB`).
pub(crate) const MAX_INLINE_DRAFT_GEOJSON_BYTES: usize = 256 * 1024;

/// Persistence view of a loaded vector overlay layer for `v1` `session.json` /
/// `.veldmap.json` serialization without coupling `vectors` to
/// `crate::storage::session`.
#[derive(Clone, Debug)]
pub(crate) enum VectorPersistEntry<'a> {
    File {
        path: &'a Path,
        layer_name: Option<&'a str>,
        visible: bool,
        opacity: f32,
        outline_only: bool,
        style: &'a VectorStyle,
    },
    InlineDraft {
        id: String,
        name: &'a str,
        visible: bool,
        opacity: f32,
        outline_only: bool,
        style: &'a VectorStyle,
        geojson: String,
    },
}

/// Parameters for queuing a non-blocking local vector file open via
/// [`VectorManager::begin_open`].
pub(crate) struct OpenVectorRequest<'a> {
    pub(crate) path: &'a Path,
    /// Optional GeoPackage sub-layer name reserved for multi-layer `.gpkg`
    /// addressing.
    pub(crate) layer_name: Option<&'a str>,
    pub(crate) fly_to: bool,
    pub(crate) visible: bool,
    pub(crate) opacity: f32,
    pub(crate) outline_only: bool,
    pub(crate) style: VectorStyle,
    pub(crate) restore_id: Option<u64>,
}

/// Asynchronous result of a background local vector open operation.
#[derive(Clone, Debug)]
pub(crate) enum VectorIoEvent {
    Opened {
        id: VectorLayerId,
        path: PathBuf,
        bounds: Option<FootprintBounds>,
        fly_to: bool,
        restore_id: Option<u64>,
    },
    Failed {
        path: PathBuf,
        error: String,
        restore_id: Option<u64>,
    },
}

struct VectorIoCmd {
    epoch: u64,
    cancel: CancelToken,
    path: PathBuf,
    layer_name: Option<String>,
    fly_to: bool,
    visible: bool,
    opacity: f32,
    outline_only: bool,
    style: VectorStyle,
    restore_id: Option<u64>,
}

struct VectorIoResult {
    epoch: u64,
    path: PathBuf,
    layer_name: Option<String>,
    fly_to: bool,
    visible: bool,
    opacity: f32,
    outline_only: bool,
    style: VectorStyle,
    restore_id: Option<u64>,
    outcome: Result<LoadedVectorData, String>,
}

/// Spawn the dedicated single-thread background worker loading, reprojecting,
/// spatially indexing, and tessellating local vector files strictly off the UI
/// thread, independent of raster `OverlayManager`.
fn spawn_vector_io_worker(
    wakeup: Wakeup,
    shutdown: CancelToken,
) -> SingleThreadWorker<VectorIoCmd, VectorIoResult> {
    SingleThreadWorker::<VectorIoCmd, VectorIoResult>::spawn(
        "veldmap-vector-io",
        move |cmd_rx, res_tx| {
            while let Ok(cmd) = cmd_rx.recv() {
                if shutdown.is_cancelled() {
                    break;
                }
                if cmd.cancel.is_cancelled() {
                    continue;
                }
                let outcome = load_vector_file(&cmd.path, cmd.layer_name.as_deref());
                if shutdown.is_cancelled() {
                    break;
                }
                if cmd.cancel.is_cancelled() {
                    continue;
                }
                let _ = res_tx.send(VectorIoResult {
                    epoch: cmd.epoch,
                    path: cmd.path,
                    layer_name: cmd.layer_name,
                    fly_to: cmd.fly_to,
                    visible: cmd.visible,
                    opacity: cmd.opacity,
                    outline_only: cmd.outline_only,
                    style: cmd.style,
                    restore_id: cmd.restore_id,
                    outcome,
                });
                (wakeup)();
            }
        },
    )
}

fn format_non_wgs84_crs_label(crs: &CrsSpec) -> Option<String> {
    if crs.is_geographic() && crs.standard_epsg() == Some(4326) {
        return None;
    }
    if let Some(code) = crs.standard_epsg() {
        return Some(format!("EPSG:{code}"));
    }
    let label = crs.label();
    let trimmed = label.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

struct VectorLayer {
    id: VectorLayerId,
    /// Stable inline draft ID preserved across `session.json` / `.veldmap.json`
    /// round-trips for `VectorFormatKind::DrawnAoi`.
    draft_id: Option<String>,
    name: String,
    path: PathBuf,
    source_layer_name: Option<String>,
    format: VectorFormatKind,
    visible: bool,
    opacity: f32,
    outline_only: bool,
    geometry_rev: u64,
    style_rev: u64,
    style: VectorStyle,
    default_fill_color: [f32; 4],
    default_line_color: [f32; 4],
    default_color_rgb: [u8; 3],
    /// Evaluated per-feature fill RGBA colors for styled fill modes (`Categorized`
    /// / `Graduated`, `None` for uniform mode).
    cached_feature_fill_colors: Option<Arc<Vec<[u8; 4]>>>,
    /// Ephemeral analytics choropleth color override (`< 1 ms` slot-1
    /// `queue.write_buffer` update), kept strictly separate from persisted
    /// [`Self::style`] and [`Self::cached_feature_fill_colors`] and honored
    /// even when `outline_only == true` so outline-only choropleths render
    /// cleanly and restore `outline_only` when cleared.
    analytics_color_override: Option<Arc<Vec<[u8; 4]>>>,
    feature_count: usize,
    polygon_count: usize,
    dirty: bool,
    table: Arc<FeatureTable>,
    label_anchors: Vec<Option<FeatureLabelAnchor>>,
    feature_areas: Arc<[FeatureAreaEntry]>,
    mesh: Arc<VectorMesh>,
}

impl VectorLayer {
    fn recompute_style_colors(&mut self) {
        self.cached_feature_fill_colors =
            evaluate_feature_fill_colors(&self.table, &self.style).map(Arc::new);
        self.style_rev = self.style_rev.saturating_add(1);
    }

    fn set_analytics_color_override(&mut self, colors: Option<Arc<Vec<[u8; 4]>>>) -> bool {
        let same = match (&self.analytics_color_override, &colors) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b) || a.as_slice() == b.as_slice(),
            _ => false,
        };
        if same {
            return false;
        }
        self.analytics_color_override = colors;
        self.style_rev = self.style_rev.saturating_add(1);
        true
    }

    fn effective_fill_color(&self) -> [f32; 4] {
        if self.analytics_color_override.is_some() {
            // Active analytics choropleth overrides `outline_only` temporarily
            // via the slot-1 Unorm8x4 color buffer without mutating persisted style.
            return [1.0, 1.0, 1.0, 1.0];
        }
        if self.outline_only {
            return [1.0, 1.0, 1.0, 0.0];
        }
        if self.cached_feature_fill_colors.is_some() {
            // Per-vertex slot-1 Unorm8x4 buffer supplies sRGB RGB + fill_alpha;
            // `vec_u.color` carries `[1, 1, 1, opacity]`.
            return [1.0, 1.0, 1.0, 1.0];
        }
        let rgb = self.style.fill_rgb.map_or(
            [
                self.default_fill_color[0],
                self.default_fill_color[1],
                self.default_fill_color[2],
            ],
            |[r, g, b]| {
                [
                    f32::from(r) / 255.0,
                    f32::from(g) / 255.0,
                    f32::from(b) / 255.0,
                ]
            },
        );
        let alpha = if (self.style.fill_alpha - style::DEFAULT_VECTOR_FILL_ALPHA).abs()
            <= f32::EPSILON
            && self.style.fill_rgb.is_none()
        {
            self.default_fill_color[3]
        } else {
            self.style.fill_alpha.clamp(0.0, 1.0)
        };
        [rgb[0], rgb[1], rgb[2], alpha]
    }

    fn effective_line_color(&self) -> [f32; 4] {
        match self.style.line_rgb {
            Some([r, g, b]) => [
                f32::from(r) / 255.0,
                f32::from(g) / 255.0,
                f32::from(b) / 255.0,
                0.95,
            ],
            None => self.default_line_color,
        }
    }

    fn swatch_rgb(&self) -> [u8; 3] {
        self.style
            .line_rgb
            .or(self.style.fill_rgb)
            .unwrap_or(self.default_color_rgb)
    }
}

const VECTOR_PALETTE: [([f32; 4], [f32; 4], [u8; 3]); 6] = [
    (
        [0.12, 0.56, 0.92, 0.28],
        [0.28, 0.78, 1.0, 0.95],
        [72, 198, 255],
    ),
    (
        [0.96, 0.58, 0.12, 0.28],
        [1.0, 0.74, 0.25, 0.95],
        [255, 189, 64],
    ),
    (
        [0.16, 0.78, 0.45, 0.28],
        [0.30, 0.94, 0.58, 0.95],
        [76, 240, 148],
    ),
    (
        [0.88, 0.26, 0.54, 0.28],
        [1.0, 0.45, 0.70, 0.95],
        [255, 115, 178],
    ),
    (
        [0.62, 0.40, 0.95, 0.28],
        [0.78, 0.60, 1.0, 0.95],
        [199, 153, 255],
    ),
    (
        [0.92, 0.86, 0.18, 0.28],
        [1.0, 0.95, 0.40, 0.95],
        [255, 242, 102],
    ),
];

/// Ordered stack of loaded vector overlays.
struct VectorLayerStack {
    next_id: u64,
    next_drawn_aoi_num: u64,
    content_rev: u64,
    layers: Vec<VectorLayer>,
}

impl Default for VectorLayerStack {
    fn default() -> Self {
        Self {
            next_id: 1,
            next_drawn_aoi_num: 1,
            content_rev: 1,
            layers: Vec::new(),
        }
    }
}

/// Metadata + inline GeoJSON payload used to restore a persisted `DrawnAoi`
/// draft from `session.json` or `.veldmap.json` into a live editable vector layer.
pub(crate) struct InlineDraftRestoreSpec<'a> {
    pub(crate) draft_id: Option<String>,
    pub(crate) name: String,
    pub(crate) visible: bool,
    pub(crate) opacity: f32,
    pub(crate) outline_only: bool,
    pub(crate) style: VectorStyle,
    pub(crate) geojson: &'a str,
}

impl VectorLayerStack {
    fn alloc_drawn_aoi_name(&mut self) -> String {
        let num = self.next_drawn_aoi_num;
        self.next_drawn_aoi_num = self.next_drawn_aoi_num.saturating_add(1);
        format!("Drawn AOI #{num}")
    }

    fn can_persist_inline_draft(layer: &VectorLayer) -> Option<String> {
        if layer.format != VectorFormatKind::DrawnAoi
            || !layer.path.as_os_str().is_empty()
            || layer.feature_count == 0
            || layer.feature_count > MAX_INLINE_DRAFT_FEATURES
        {
            return None;
        }
        let geojson = export_geojson_feature_collection(&layer.table.to_geojson());
        (geojson.len() <= MAX_INLINE_DRAFT_GEOJSON_BYTES).then_some(geojson)
    }

    fn is_persisted(&self, id: VectorLayerId) -> bool {
        self.layers.iter().find(|l| l.id == id).is_some_and(|l| {
            !l.path.as_os_str().is_empty() || Self::can_persist_inline_draft(l).is_some()
        })
    }

    #[cfg(test)]
    fn push_loaded(
        &mut self,
        data: LoadedVectorData,
        visible: bool,
        opacity: f32,
        outline_only: bool,
        style: VectorStyle,
    ) -> (VectorLayerId, Option<FootprintBounds>) {
        self.push_loaded_with_layer_name(data, None, visible, opacity, outline_only, style)
    }

    fn push_loaded_with_layer_name(
        &mut self,
        data: LoadedVectorData,
        layer_name: Option<String>,
        visible: bool,
        opacity: f32,
        outline_only: bool,
        mut style: VectorStyle,
    ) -> (VectorLayerId, Option<FootprintBounds>) {
        style.sanitize();
        let bounds = data.mesh.bounds;
        let id = VectorLayerId(self.next_id);
        self.next_id = self.next_id.saturating_add(1);
        let palette_idx = id.0.saturating_sub(1) as usize % VECTOR_PALETTE.len();
        let (default_fill_color, default_line_color, default_color_rgb) =
            VECTOR_PALETTE[palette_idx];
        let name = display_name_from_path(&data.path);
        let source_layer_name = layer_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let cached_feature_fill_colors =
            evaluate_feature_fill_colors(&data.table, &style).map(Arc::new);

        self.layers.push(VectorLayer {
            id,
            draft_id: None,
            name,
            path: data.path,
            source_layer_name,
            format: data.format,
            visible,
            opacity: clamp_opacity(opacity),
            outline_only,
            geometry_rev: 1,
            style_rev: 1,
            style,
            default_fill_color,
            default_line_color,
            default_color_rgb,
            cached_feature_fill_colors,
            analytics_color_override: None,
            feature_count: data.feature_count,
            polygon_count: data.polygon_count,
            dirty: false,
            table: data.table,
            label_anchors: data.label_anchors,
            feature_areas: data.feature_areas,
            mesh: data.mesh,
        });
        self.content_rev = self.content_rev.wrapping_add(1);
        (id, bounds)
    }

    fn set_visible(&mut self, id: VectorLayerId, visible: bool) -> bool {
        let Some(layer) = self.layers.iter_mut().find(|l| l.id == id) else {
            return false;
        };
        if layer.visible == visible {
            return false;
        }
        layer.visible = visible;
        true
    }

    fn set_opacity(&mut self, id: VectorLayerId, opacity: f32) -> bool {
        let clamped = clamp_opacity(opacity);
        let Some(layer) = self.layers.iter_mut().find(|l| l.id == id) else {
            return false;
        };
        if (layer.opacity - clamped).abs() <= f32::EPSILON {
            return false;
        }
        layer.opacity = clamped;
        true
    }

    fn set_outline_only(&mut self, id: VectorLayerId, outline_only: bool) -> bool {
        let Some(layer) = self.layers.iter_mut().find(|l| l.id == id) else {
            return false;
        };
        if layer.outline_only == outline_only {
            return false;
        }
        layer.outline_only = outline_only;
        true
    }

    fn set_style(&mut self, id: VectorLayerId, mut style: VectorStyle) -> bool {
        style.sanitize();
        let Some(layer) = self.layers.iter_mut().find(|l| l.id == id) else {
            return false;
        };
        if layer.style == style {
            return false;
        }
        // Only recompute the slot-1 per-vertex color table and bump `style_rev`
        // when per-feature fill colors actually change (stroke width, label, or
        // uniform color/alpha edits flow through `VectorUniform` without a GPU
        // color-buffer write).
        let fill_colors_changed = layer.style.fill_mode != style.fill_mode
            || (!matches!(style.fill_mode, VectorFillMode::Uniform)
                && layer.style.fill_alpha != style.fill_alpha);
        layer.style = style;
        if fill_colors_changed {
            layer.recompute_style_colors();
        }
        true
    }

    fn remove(&mut self, id: VectorLayerId) -> bool {
        let Some(idx) = self.layers.iter().position(|l| l.id == id) else {
            return false;
        };
        self.layers.remove(idx);
        self.content_rev = self.content_rev.wrapping_add(1);
        true
    }

    fn clear(&mut self) -> bool {
        let had = !self.layers.is_empty();
        self.layers.clear();
        if had {
            self.content_rev = self.content_rev.wrapping_add(1);
        }
        had
    }

    fn len(&self) -> usize {
        self.layers.len()
    }

    fn summaries(&self) -> Vec<VectorLayerSummary> {
        self.layers
            .iter()
            .map(|l| VectorLayerSummary {
                id: l.id,
                name: l.name.clone(),
                path: l.path.clone(),
                format: l.format,
                source_crs_label: format_non_wgs84_crs_label(l.table.source_crs()),
                datum_warning: l
                    .table
                    .source_crs()
                    .datum_warning()
                    .map(veldmap_core::geo::DatumWarning::message),
                is_web_mercator: l.table.source_crs().is_web_mercator(),
                visible: l.visible,
                opacity: l.opacity,
                outline_only: l.outline_only,
                style: l.style.clone(),
                columns: VectorColumnInfo::from_table(&l.table),
                feature_count: l.feature_count,
                triangle_count: l.mesh.fill_triangle_count(),
                line_segment_count: l.mesh.line_segment_count(),
                point_count: l.mesh.point_count(),
                truncated: l.mesh.truncated,
                footprint: l.mesh.bounds,
                has_polygons: l.polygon_count > 0,
                is_dirty: l.dirty,
                color_rgb: l.swatch_rgb(),
            })
            .collect()
    }

    fn draw_layers(&self) -> Vec<DrawVectorLayer> {
        self.layers
            .iter()
            .filter(|l| l.visible && l.opacity > 0.001)
            .map(|l| DrawVectorLayer {
                id: DrawVectorId::Layer(l.id.0),
                geometry_rev: l.geometry_rev,
                style_rev: l.style_rev,
                opacity: l.opacity,
                fill_color: l.effective_fill_color(),
                feature_fill_colors: l
                    .analytics_color_override
                    .clone()
                    .or_else(|| l.cached_feature_fill_colors.clone()),
                line_color: l.effective_line_color(),
                stroke_width_px: l.style.stroke_width_px,
                hatch_spacing_px: 0.0,
                mesh: Arc::clone(&l.mesh),
            })
            .collect()
    }

    fn project_labels(
        &self,
        camera: &Camera,
        viewport_rect: [f32; 4],
        aspect: f64,
    ) -> Vec<ProjectedVectorLabel> {
        let inputs: Vec<LabelLayerInput<'_>> = self
            .layers
            .iter()
            .rev()
            .filter(|l| l.visible && l.opacity > 0.001 && l.style.label.column.is_some())
            .map(|l| LabelLayerInput {
                table: &l.table,
                anchors: &l.label_anchors,
                label_style: &l.style.label,
                accent_rgb: l.swatch_rgb(),
            })
            .collect();
        if inputs.is_empty() {
            return Vec::new();
        }
        project_and_decollide_labels(camera, viewport_rect, aspect, &inputs)
    }

    fn saved_entries_iter(&self) -> impl Iterator<Item = VectorPersistEntry<'_>> {
        self.layers.iter().filter_map(|l| {
            if !l.path.as_os_str().is_empty() {
                Some(VectorPersistEntry::File {
                    path: &l.path,
                    layer_name: l.source_layer_name.as_deref(),
                    visible: l.visible,
                    opacity: l.opacity,
                    outline_only: l.outline_only,
                    style: &l.style,
                })
            } else {
                let geojson = Self::can_persist_inline_draft(l)?;
                let id = l
                    .draft_id
                    .clone()
                    .unwrap_or_else(|| format!("draft-{}", l.id.0));
                Some(VectorPersistEntry::InlineDraft {
                    id,
                    name: &l.name,
                    visible: l.visible,
                    opacity: l.opacity,
                    outline_only: l.outline_only,
                    style: &l.style,
                    geojson,
                })
            }
        })
    }

    fn layer_name(&self, id: VectorLayerId) -> Option<&str> {
        self.layers
            .iter()
            .find(|l| l.id == id)
            .map(|l| l.name.as_str())
    }

    fn table(&self, id: VectorLayerId) -> Option<Arc<FeatureTable>> {
        self.layers
            .iter()
            .find(|l| l.id == id)
            .map(|l| Arc::clone(&l.table))
    }

    fn layer_wgs84_bbox(&self, id: VectorLayerId) -> Option<[f64; 4]> {
        fn push_lon_arc(
            min_lon: f64,
            max_lon: f64,
            intervals: &mut Vec<(f64, f64)>,
            full_circle: &mut bool,
        ) {
            let span = max_lon - min_lon;
            if span >= 360.0 - 1e-9 {
                *full_circle = true;
                return;
            }
            let w = if (-180.0..=180.0).contains(&min_lon) && max_lon <= 180.0 {
                min_lon
            } else {
                ((min_lon + 180.0).rem_euclid(360.0)) - 180.0
            };
            let e = w + span;
            if e <= 180.0 {
                intervals.push((w, e));
            } else {
                intervals.push((w, 180.0));
                intervals.push((-180.0, (e - 360.0).clamp(-180.0, 180.0)));
            }
        }

        fn unwind_lon(prev: f64, lon: f64) -> f64 {
            let d = lon - prev;
            if d > 180.0 || d < -180.0 {
                prev + ((d + 180.0).rem_euclid(360.0) - 180.0)
            } else {
                lon
            }
        }

        fn collect_seq(
            pts: &[veldmap_core::geo::GeoPoint],
            closed_ring: bool,
            south: &mut f64,
            north: &mut f64,
            intervals: &mut Vec<(f64, f64)>,
            full_circle: &mut bool,
        ) {
            let mut prev_lon: Option<f64> = None;
            let mut first_lon: Option<f64> = None;
            let mut min_lon = f64::INFINITY;
            let mut max_lon = f64::NEG_INFINITY;
            for pt in pts {
                if !(pt.lat.is_finite() && pt.lon.is_finite()) {
                    continue;
                }
                *south = south.min(pt.lat);
                *north = north.max(pt.lat);
                let unwound = match prev_lon {
                    None => {
                        first_lon = Some(pt.lon);
                        pt.lon
                    }
                    Some(prev) => unwind_lon(prev, pt.lon),
                };
                prev_lon = Some(unwound);
                min_lon = min_lon.min(unwound);
                max_lon = max_lon.max(unwound);
            }
            if closed_ring && let (Some(prev), Some(first)) = (prev_lon, first_lon) {
                let close_lon = unwind_lon(prev, first);
                min_lon = min_lon.min(close_lon);
                max_lon = max_lon.max(close_lon);
            }
            if prev_lon.is_some() {
                push_lon_arc(min_lon, max_lon, intervals, full_circle);
            }
        }

        let layer = self.layers.iter().find(|l| l.id == id)?;
        let mut south = f64::INFINITY;
        let mut north = f64::NEG_INFINITY;
        let mut intervals: Vec<(f64, f64)> = Vec::new();
        let mut full_circle = false;

        for geom in layer.table.geometries().iter().flatten() {
            match geom {
                GeoJsonGeometry::Point(pt) => {
                    if pt.lat.is_finite() && pt.lon.is_finite() {
                        south = south.min(pt.lat);
                        north = north.max(pt.lat);
                        push_lon_arc(pt.lon, pt.lon, &mut intervals, &mut full_circle);
                    }
                }
                GeoJsonGeometry::MultiPoint(pts) => {
                    for pt in pts {
                        if pt.lat.is_finite() && pt.lon.is_finite() {
                            south = south.min(pt.lat);
                            north = north.max(pt.lat);
                            push_lon_arc(pt.lon, pt.lon, &mut intervals, &mut full_circle);
                        }
                    }
                }
                GeoJsonGeometry::LineString(pts) => {
                    collect_seq(
                        pts,
                        false,
                        &mut south,
                        &mut north,
                        &mut intervals,
                        &mut full_circle,
                    );
                }
                GeoJsonGeometry::MultiLineString(lines) => {
                    for line in lines {
                        collect_seq(
                            line,
                            false,
                            &mut south,
                            &mut north,
                            &mut intervals,
                            &mut full_circle,
                        );
                    }
                }
                GeoJsonGeometry::Polygon(poly) => {
                    collect_seq(
                        &poly.exterior.points,
                        true,
                        &mut south,
                        &mut north,
                        &mut intervals,
                        &mut full_circle,
                    );
                    for hole in &poly.holes {
                        collect_seq(
                            &hole.points,
                            true,
                            &mut south,
                            &mut north,
                            &mut intervals,
                            &mut full_circle,
                        );
                    }
                }
                GeoJsonGeometry::MultiPolygon(polys) => {
                    for poly in polys {
                        collect_seq(
                            &poly.exterior.points,
                            true,
                            &mut south,
                            &mut north,
                            &mut intervals,
                            &mut full_circle,
                        );
                        for hole in &poly.holes {
                            collect_seq(
                                &hole.points,
                                true,
                                &mut south,
                                &mut north,
                                &mut intervals,
                                &mut full_circle,
                            );
                        }
                    }
                }
            }
        }

        if !(south.is_finite() && north.is_finite()) {
            return None;
        }
        if full_circle {
            return Some([-180.0, south, 180.0, north]);
        }
        if intervals.is_empty() {
            return None;
        }
        intervals.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
        let mut merged: Vec<(f64, f64)> = Vec::with_capacity(intervals.len());
        for (lo, hi) in intervals {
            if let Some(last) = merged.last_mut()
                && lo <= last.1 + 1e-12
            {
                last.1 = last.1.max(hi);
            } else {
                merged.push((lo, hi));
            }
        }
        let mut max_gap = (merged[0].0 + 360.0) - merged[merged.len() - 1].1;
        let mut gap_after_idx: Option<usize> = None;
        for i in 0..merged.len() - 1 {
            let gap = merged[i + 1].0 - merged[i].1;
            if gap > max_gap {
                max_gap = gap;
                gap_after_idx = Some(i);
            }
        }
        if max_gap <= 1e-9 {
            return Some([-180.0, south, 180.0, north]);
        }
        let (west, east) = match gap_after_idx {
            None => (merged[0].0, merged[merged.len() - 1].1),
            Some(k) => (merged[k + 1].0, merged[k].1),
        };
        Some([west, south, east, north])
    }

    fn polygon_aoi_options(&self) -> Vec<PolygonAoiOption> {
        self.layers
            .iter()
            .filter(|l| l.polygon_count > 0)
            .map(|l| PolygonAoiOption {
                id: l.id,
                name: l.name.clone(),
                polygon_count: l.polygon_count,
            })
            .collect()
    }

    /// Combine all `Polygon` and `MultiPolygon` features in `id` into a single
    /// RFC 7946 `Polygon` (when 1 polygon) or `MultiPolygon` (when `> 1`
    /// polygons), returning `(geometry, total_polygon_count)`.
    fn combined_polygon_geometry(&self, id: VectorLayerId) -> Option<(GeoJsonGeometry, usize)> {
        let layer = self.layers.iter().find(|l| l.id == id)?;
        let mut polys = Vec::new();
        for geom in layer.table.geometries().iter().flatten() {
            match geom {
                GeoJsonGeometry::Polygon(p) => polys.push(p.clone()),
                GeoJsonGeometry::MultiPolygon(ps) => polys.extend(ps.iter().cloned()),
                _ => {}
            }
        }
        let count = polys.len();
        match count {
            0 => None,
            1 => Some((GeoJsonGeometry::Polygon(polys.remove(0)), 1)),
            _ => Some((GeoJsonGeometry::MultiPolygon(polys), count)),
        }
    }

    /// Insert an in-memory drawn polygon AOI layer (e.g. from `"Draw Polygon AOI"`)
    /// so it immediately works with Zonal Stats, STAC AOI, and linked highlights.
    fn push_in_memory_polygon(
        &mut self,
        name: String,
        geometry: GeoJsonGeometry,
    ) -> (VectorLayerId, Option<FootprintBounds>) {
        let id = VectorLayerId(self.next_id);
        self.next_id = self.next_id.saturating_add(1);
        let palette_idx = id.0.saturating_sub(1) as usize % VECTOR_PALETTE.len();
        let (default_fill_color, default_line_color, default_color_rgb) =
            VECTOR_PALETTE[palette_idx];
        let polygon_count = usize::from(matches!(
            geometry,
            GeoJsonGeometry::Polygon(_) | GeoJsonGeometry::MultiPolygon(_)
        ));
        let feature_id = format!("aoi_{}", id.0);
        let table = match FeatureTableBuilder::new(CrsSpec::wgs84(), Vec::new()) {
            Ok(mut builder) => {
                let _ = builder.push_row(
                    Some(feature_id),
                    Some(name.clone()),
                    Some(geometry),
                    Vec::new(),
                );
                Arc::new(builder.finish())
            }
            Err(_) => Arc::new(FeatureTable::empty()),
        };
        let mesh = Arc::new(VectorMesh::from_feature_table(
            &table,
            DEFAULT_VECTOR_MAX_CHORD_DEG,
        ));
        let label_anchors = compute_table_label_anchors(&table);
        let feature_areas = compute_table_areas(&table);
        let bounds = mesh.bounds;
        self.layers.push(VectorLayer {
            id,
            draft_id: Some(format!("draft-{}", id.0)),
            name,
            path: PathBuf::new(),
            source_layer_name: None,
            format: VectorFormatKind::DrawnAoi,
            visible: true,
            opacity: 1.0,
            outline_only: false,
            geometry_rev: 1,
            style_rev: 1,
            style: VectorStyle::default(),
            default_fill_color,
            default_line_color,
            default_color_rgb,
            cached_feature_fill_colors: None,
            analytics_color_override: None,
            feature_count: 1,
            polygon_count,
            dirty: true,
            table,
            label_anchors,
            feature_areas,
            mesh,
        });
        self.content_rev = self.content_rev.wrapping_add(1);
        (id, bounds)
    }

    fn restore_inline_draft(
        &mut self,
        spec: InlineDraftRestoreSpec<'_>,
    ) -> Result<(VectorLayerId, Option<FootprintBounds>), String> {
        let InlineDraftRestoreSpec {
            draft_id,
            name,
            visible,
            opacity,
            outline_only,
            mut style,
            geojson,
        } = spec;
        if geojson.len() > MAX_INLINE_DRAFT_GEOJSON_BYTES {
            return Err("inline draft GeoJSON exceeds 256 KiB limit".to_owned());
        }
        let collection = parse_geojson(geojson)
            .map_err(|e| format!("failed to parse inline draft GeoJSON: {e}"))?;
        if collection.features.is_empty() || collection.features.len() > MAX_INLINE_DRAFT_FEATURES {
            return Err("inline draft feature count out of bounds (1..=256)".to_owned());
        }
        let table = FeatureTable::from_geojson(&collection);
        let feature_count = table.len();
        let polygon_count = table
            .geometries()
            .iter()
            .flatten()
            .filter(|g| {
                matches!(
                    g,
                    GeoJsonGeometry::Polygon(_) | GeoJsonGeometry::MultiPolygon(_)
                )
            })
            .count();
        let table_arc = Arc::new(table);
        let mesh = Arc::new(VectorMesh::from_feature_table(
            &table_arc,
            DEFAULT_VECTOR_MAX_CHORD_DEG,
        ));
        if mesh.is_empty() {
            return Err("inline draft contains no renderable geometries".to_owned());
        }
        let label_anchors = compute_table_label_anchors(&table_arc);
        let feature_areas = compute_table_areas(&table_arc);
        let bounds = mesh.bounds;
        style.sanitize();
        let cached_feature_fill_colors =
            evaluate_feature_fill_colors(&table_arc, &style).map(Arc::new);

        let id = VectorLayerId(self.next_id);
        self.next_id = self.next_id.saturating_add(1);
        if let Some(num) = name
            .strip_prefix("Drawn AOI #")
            .and_then(|s| s.trim().parse::<u64>().ok())
        {
            self.next_drawn_aoi_num = self.next_drawn_aoi_num.max(num.saturating_add(1));
        }
        let palette_idx = id.0.saturating_sub(1) as usize % VECTOR_PALETTE.len();
        let (default_fill_color, default_line_color, default_color_rgb) =
            VECTOR_PALETTE[palette_idx];
        let trimmed_name = name.trim();
        let display_name = if trimmed_name.is_empty() {
            self.alloc_drawn_aoi_name()
        } else {
            trimmed_name.to_owned()
        };
        let resolved_draft_id = draft_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("draft-{}", id.0));

        self.layers.push(VectorLayer {
            id,
            draft_id: Some(resolved_draft_id),
            name: display_name,
            path: PathBuf::new(),
            source_layer_name: None,
            format: VectorFormatKind::DrawnAoi,
            visible,
            opacity: clamp_opacity(opacity),
            outline_only,
            geometry_rev: 1,
            style_rev: 1,
            style,
            default_fill_color,
            default_line_color,
            default_color_rgb,
            cached_feature_fill_colors,
            analytics_color_override: None,
            feature_count,
            polygon_count,
            dirty: false,
            table: table_arc,
            label_anchors,
            feature_areas,
            mesh,
        });
        self.content_rev = self.content_rev.wrapping_add(1);
        Ok((id, bounds))
    }

    fn search_features(&self, query: &str, limit: usize) -> Vec<VectorFeatureSearchHit> {
        let trimmed = query.trim();
        if trimmed.is_empty() || limit == 0 {
            return Vec::new();
        }
        let needle = trimmed.to_lowercase();
        let mut hits = Vec::with_capacity(limit.min(16));
        for layer in self.layers.iter().rev() {
            let remaining = limit.saturating_sub(hits.len());
            if remaining == 0 {
                break;
            }
            for row in layer.table.search_text(trimmed, remaining) {
                let feature_id = layer
                    .table
                    .feature_id(row)
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("feature_{row}"));
                let feature_name = layer.table.feature_name(row).map(str::to_owned);
                let id_or_name_matched = feature_id.to_lowercase().contains(&needle)
                    || feature_name
                        .as_deref()
                        .is_some_and(|n| n.to_lowercase().contains(&needle));
                let matched_detail = if id_or_name_matched {
                    None
                } else {
                    layer
                        .table
                        .formatted_row_attributes(row)
                        .into_iter()
                        .find(|(_, v)| v.to_lowercase().contains(&needle))
                        .map(|(k, v)| format!("{k}: {v}"))
                };
                let bounds = layer.table.geometry(row).and_then(GeoJsonGeometry::bounds);
                hits.push(VectorFeatureSearchHit {
                    feature_ref: FeatureRef {
                        layer_id: layer.id,
                        row_index: row,
                    },
                    layer_name: layer.name.clone(),
                    feature_id,
                    feature_name,
                    matched_detail,
                    bounds,
                });
                if hits.len() >= limit {
                    return hits;
                }
            }
        }
        hits
    }

    fn inspect_at(
        &self,
        pt: veldmap_core::geo::GeoPoint,
        tolerance_m: f64,
    ) -> Vec<InspectedVectorHit> {
        let mut hits = Vec::new();
        for layer in self.layers.iter().rev() {
            if !layer.visible || layer.opacity <= 0.001 {
                continue;
            }
            if let Some(bounds) = layer.mesh.bounds
                && !bounds.might_intersect_point_m(pt.lat, pt.lon, tolerance_m)
            {
                continue;
            }
            let crs_label = format_non_wgs84_crs_label(layer.table.source_crs());
            // Use `FeatureTable::hit_test` backed by the 3D unit-sphere `rstar`
            // spatial index instead of linear feature scanning.
            for row in layer.table.hit_test(pt, tolerance_m) {
                let Some(geom) = layer.table.geometry(row) else {
                    continue;
                };
                let mut properties = layer.table.formatted_row_attributes(row);
                let truncated_property_count = properties
                    .len()
                    .saturating_sub(MAX_INSPECT_PROPERTIES_PER_FEATURE);
                properties.truncate(MAX_INSPECT_PROPERTIES_PER_FEATURE);
                let feature_id = layer
                    .table
                    .feature_id(row)
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("feature_{row}"));
                hits.push(InspectedVectorHit {
                    feature_ref: FeatureRef {
                        layer_id: layer.id,
                        row_index: row,
                    },
                    layer_name: layer.name.clone(),
                    feature_id,
                    feature_name: layer.table.feature_name(row).map(str::to_owned),
                    geometry_kind: geom.kind_label(),
                    source_crs_label: crs_label.clone(),
                    geodesic_area_m2: layer.table.feature_geodesic_area_m2(row),
                    planar_area: layer.table.feature_planar_area_m2(row),
                    properties,
                    truncated_property_count,
                });
                if hits.len() >= MAX_INSPECT_VECTOR_HITS {
                    return hits;
                }
            }
        }
        hits
    }
}

/// Facade coordinating read-only GeoJSON / GeoPackage / Shapefile vector
/// overlays and their dedicated off-UI-thread I/O worker.
pub(crate) struct VectorManager {
    stack: VectorLayerStack,
    selected_feature: Option<FeatureRef>,
    selected_highlight_rev: u64,
    selected_highlight_layer: Option<DrawVectorLayer>,
    shutdown: CancelToken,
    workspace_cancel: CancelToken,
    workspace_epoch: u64,
    io: SingleThreadWorker<VectorIoCmd, VectorIoResult>,
}

/// Presentation-ready vector feature hit returned by
/// [`VectorManager::inspect_at`] for the Click-to-Inspect popover (keeping
/// `serde_json` encapsulated inside `veldmap-core`).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct InspectedVectorHit {
    pub(crate) feature_ref: FeatureRef,
    pub(crate) layer_name: String,
    pub(crate) feature_id: String,
    pub(crate) feature_name: Option<String>,
    pub(crate) geometry_kind: &'static str,
    pub(crate) source_crs_label: Option<String>,
    pub(crate) geodesic_area_m2: Option<f64>,
    pub(crate) planar_area: Option<PlanarPolygonMeasurement>,
    pub(crate) properties: Vec<(String, String)>,
    pub(crate) truncated_property_count: usize,
}

/// Instant text-search match across loaded [`FeatureTable`]s (Tier 3 of the
/// Local-First Omnibar).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct VectorFeatureSearchHit {
    pub(crate) feature_ref: FeatureRef,
    pub(crate) layer_name: String,
    pub(crate) feature_id: String,
    pub(crate) feature_name: Option<String>,
    pub(crate) matched_detail: Option<String>,
    pub(crate) bounds: Option<FootprintBounds>,
}

const MAX_INSPECT_VECTOR_HITS: usize = 16;
const MAX_INSPECT_PROPERTIES_PER_FEATURE: usize = 64;

impl VectorManager {
    pub(crate) fn new(wakeup: Wakeup, shutdown: CancelToken) -> Self {
        let workspace_cancel = shutdown.child_token();
        Self {
            stack: VectorLayerStack::default(),
            selected_feature: None,
            selected_highlight_rev: 0,
            selected_highlight_layer: None,
            shutdown: shutdown.clone(),
            workspace_cancel,
            workspace_epoch: 1,
            io: spawn_vector_io_worker(wakeup, shutdown),
        }
    }

    /// Queue a non-blocking local GeoJSON / GeoPackage / Shapefile open onto
    /// the background worker.
    pub(crate) fn begin_open(&self, request: OpenVectorRequest<'_>) -> Result<(), String> {
        let cmd = VectorIoCmd {
            epoch: self.workspace_epoch,
            cancel: self.workspace_cancel.child_token(),
            path: request.path.to_path_buf(),
            layer_name: request.layer_name.map(str::to_owned),
            fly_to: request.fly_to,
            visible: request.visible,
            opacity: clamp_opacity(request.opacity),
            outline_only: request.outline_only,
            style: request.style,
            restore_id: request.restore_id,
        };
        if self.io.send(cmd) {
            Ok(())
        } else {
            Err("vector I/O worker is unavailable".to_owned())
        }
    }

    /// Drain completed background vector open events into the vector stack.
    pub(crate) fn poll_events(&mut self) -> Vec<VectorIoEvent> {
        let mut events = Vec::new();
        while let Some(res) = self.io.try_recv() {
            if res.epoch != self.workspace_epoch {
                continue;
            }
            match res.outcome {
                Ok(data) => {
                    let path = data.path.clone();
                    let (id, bounds) = self.stack.push_loaded_with_layer_name(
                        data,
                        res.layer_name,
                        res.visible,
                        res.opacity,
                        res.outline_only,
                        res.style,
                    );
                    events.push(VectorIoEvent::Opened {
                        id,
                        path,
                        bounds,
                        fly_to: res.fly_to,
                        restore_id: res.restore_id,
                    });
                }
                Err(error) => {
                    events.push(VectorIoEvent::Failed {
                        path: res.path,
                        error,
                        restore_id: res.restore_id,
                    });
                }
            }
        }
        events
    }

    pub(crate) fn clear(&mut self) -> bool {
        self.workspace_cancel.cancel();
        self.workspace_cancel = self.shutdown.child_token();
        self.workspace_epoch = self.workspace_epoch.saturating_add(1);
        let cleared_sel = self.select_feature(None);
        self.stack.clear() || cleared_sel
    }

    /// Number of currently loaded vector layers.
    pub(crate) fn len(&self) -> usize {
        self.stack.len()
    }

    /// Monotonic revision bumped whenever vector layers are added, removed, or
    /// cleared (used to memoize Omnibar Tier 3 feature lookups).
    pub(crate) const fn content_rev(&self) -> u64 {
        self.stack.content_rev
    }

    /// Instant case-insensitive search across all loaded [`FeatureTable`] IDs,
    /// names, and attribute columns (Tier 3 of the Local-First Omnibar).
    pub(crate) fn search_features(&self, query: &str, limit: usize) -> Vec<VectorFeatureSearchHit> {
        self.stack.search_features(query, limit)
    }

    pub(crate) fn summaries(&self) -> Vec<VectorLayerSummary> {
        self.stack.summaries()
    }

    /// Hit-test visible vector layers top-to-bottom at `pt` using each layer's
    /// 3D unit-sphere `rstar` spatial index and exact geometry checks.
    pub(crate) fn inspect_at(
        &self,
        pt: veldmap_core::geo::GeoPoint,
        tolerance_m: f64,
    ) -> Vec<InspectedVectorHit> {
        self.stack.inspect_at(pt, tolerance_m)
    }

    /// Project and de-collide screen-space labels for all visible vector layers
    /// with labeling enabled.
    pub(crate) fn project_labels(
        &self,
        camera: &Camera,
        viewport_rect: [f32; 4],
        aspect: f64,
    ) -> Vec<ProjectedVectorLabel> {
        self.stack.project_labels(camera, viewport_rect, aspect)
    }

    pub(crate) fn saved_entries_iter(&self) -> impl Iterator<Item = VectorPersistEntry<'_>> {
        self.stack.saved_entries_iter()
    }

    /// Apply a [`VectorEdit`] to `id`, returning `true` if layer state changed.
    pub(crate) fn edit(&mut self, id: VectorLayerId, edit: VectorEdit) -> bool {
        let clear_selection = matches!(edit, VectorEdit::Remove | VectorEdit::SetVisible(false))
            && self.selected_feature.is_some_and(|sel| sel.layer_id == id);
        let changed = match edit {
            VectorEdit::SetVisible(visible) => self.stack.set_visible(id, visible),
            VectorEdit::SetOpacity(opacity) => self.stack.set_opacity(id, opacity),
            VectorEdit::SetOutlineOnly(outline_only) => {
                self.stack.set_outline_only(id, outline_only)
            }
            VectorEdit::SetStyle(style) => self.stack.set_style(id, style),
            VectorEdit::Remove => self.stack.remove(id),
        };
        if clear_selection {
            let _ = self.select_feature(None);
        }
        changed || clear_selection
    }

    /// Return the currently selected vector feature (shared between unified
    /// Click-to-Inspect globe highlighting and Inspector selection).
    pub(crate) const fn selected_feature(&self) -> Option<FeatureRef> {
        self.selected_feature
    }

    /// Select or clear the highlighted vector feature on the globe, returning
    /// `true` when selection state changed.
    pub(crate) fn select_feature(&mut self, feature: Option<FeatureRef>) -> bool {
        if self.selected_feature == feature {
            return false;
        }
        let Some(target) = feature else {
            self.selected_feature = None;
            self.selected_highlight_layer = None;
            return true;
        };
        let Some(table) = self.stack.table(target.layer_id) else {
            let had = self.selected_feature.take().is_some();
            self.selected_highlight_layer = None;
            return had;
        };
        let Some(geometry) = table.geometry(target.row_index).cloned() else {
            let had = self.selected_feature.take().is_some();
            self.selected_highlight_layer = None;
            return had;
        };
        let collection = GeoJsonFeatureCollection {
            features: vec![GeoJsonFeature::new(None, geometry)],
        };
        let mesh = Arc::new(VectorMesh::from_collection(
            &collection,
            DEFAULT_VECTOR_MAX_CHORD_DEG,
        ));
        self.selected_highlight_rev = self.selected_highlight_rev.saturating_add(1);
        self.selected_feature = Some(target);
        self.selected_highlight_layer = Some(DrawVectorLayer {
            id: DrawVectorId::SelectedFeature,
            geometry_rev: self.selected_highlight_rev,
            style_rev: self.selected_highlight_rev,
            mesh,
            feature_fill_colors: None,
            fill_color: [0.15, 0.78, 0.96, 0.24],
            line_color: [0.20, 0.88, 1.0, 0.98],
            stroke_width_px: 3.0,
            hatch_spacing_px: 0.0,
            opacity: 1.0,
        });
        true
    }

    /// Return the transient highlight [`DrawVectorLayer`] for the currently
    /// selected feature, if any.
    pub(crate) fn selected_feature_draw_layer(&self) -> Option<DrawVectorLayer> {
        self.selected_highlight_layer.clone()
    }

    /// Return the geographic bounding box of `feature`, if loaded and finite.
    pub(crate) fn feature_bounds(&self, feature: FeatureRef) -> Option<FootprintBounds> {
        let table = self.stack.table(feature.layer_id)?;
        table.geometry(feature.row_index)?.bounds()
    }

    /// Build an `O(1)` opaque read-only Cadastral [`ParcelTableView`] for `id`
    /// (keeping `VectorManager` and `FeatureTable` outside `crate::ui`).
    pub(crate) fn parcel_table_view(&self, id: VectorLayerId) -> Option<ParcelTableView> {
        let layer = self.stack.layers.iter().find(|l| l.id == id)?;
        Some(ParcelTableView::from_live(
            layer.id,
            self.stack.content_rev,
            &layer.name,
            Arc::clone(&layer.table),
            Arc::clone(&layer.feature_areas),
        ))
    }

    /// Apply or clear the sole ephemeral per-feature analytics choropleth RGBA
    /// table on `id` (`< 1 ms` slot-1 `queue.write_buffer` update via
    /// `style_rev`), clearing overrides on any other vector layers in the same
    /// pass while preserving equality deduplication on `id`. Honored even when
    /// `outline_only == true` and never mutating persisted [`VectorStyle`].
    pub(crate) fn set_analytics_color_override(
        &mut self,
        id: VectorLayerId,
        colors: Option<Arc<Vec<[u8; 4]>>>,
    ) -> bool {
        let mut changed = false;
        for layer in &mut self.stack.layers {
            let target_colors = if layer.id == id { colors.clone() } else { None };
            changed |= layer.set_analytics_color_override(target_colors);
        }
        changed
    }

    /// Clear ephemeral analytics choropleth color overrides across all loaded
    /// vector layers (restoring persisted `VectorStyle` / `outline_only`).
    pub(crate) fn clear_all_analytics_color_overrides(&mut self) -> bool {
        let mut changed = false;
        for layer in &mut self.stack.layers {
            changed |= layer.set_analytics_color_override(None);
        }
        changed
    }

    /// Insert a synthetic [`FeatureTable`] backed by a test path into the
    /// stack without background file I/O (test-only fixture helper).
    #[cfg(test)]
    pub(crate) fn add_test_table(
        &mut self,
        path: PathBuf,
        table: FeatureTable,
        visible: bool,
        opacity: f32,
        outline_only: bool,
        style: VectorStyle,
    ) -> (VectorLayerId, Option<FootprintBounds>) {
        let data = loader::finalize_loaded_table(path, VectorFormatKind::GeoJson, table)
            .unwrap_or_else(|e| panic!("add_test_table failed: {e}"));
        self.stack
            .push_loaded(data, visible, opacity, outline_only, style)
    }

    pub(crate) fn draw_layers(&self) -> Vec<DrawVectorLayer> {
        self.stack.draw_layers()
    }

    /// Return the display name for `id` without allocating summaries.
    pub(crate) fn layer_name(&self, id: VectorLayerId) -> Option<&str> {
        self.stack.layer_name(id)
    }

    /// Return the retained [`FeatureTable`] for `id` (for multi-polygon AOI
    /// zonal statistics and Active AOI Float32 GeoTIFF clipping).
    pub(crate) fn table(&self, id: VectorLayerId) -> Option<Arc<FeatureTable>> {
        self.stack.table(id)
    }

    /// Return presentation-safe selectable polygon AOI options (for Analytics
    /// and Float32 GeoTIFF export).
    pub(crate) fn layer_wgs84_bbox(&self, id: VectorLayerId) -> Option<[f64; 4]> {
        self.stack.layer_wgs84_bbox(id)
    }

    pub(crate) fn polygon_aoi_options(&self) -> Vec<PolygonAoiOption> {
        self.stack.polygon_aoi_options()
    }

    /// Union all `Polygon` and `MultiPolygon` features in `id` into a single
    /// RFC 7946 `Polygon` or `MultiPolygon` for STAC AOI queries, returning
    /// `(geometry, total_polygon_count)`.
    pub(crate) fn combined_polygon_geometry(
        &self,
        id: VectorLayerId,
    ) -> Option<(GeoJsonGeometry, usize)> {
        self.stack.combined_polygon_geometry(id)
    }

    /// Return `true` when `id` is backed by a persisted file path (rather than
    /// an ephemeral in-memory drawn AOI).
    pub(crate) fn is_persisted(&self, id: VectorLayerId) -> bool {
        self.stack.is_persisted(id)
    }

    /// Insert an in-memory drawn polygon AOI with a unique monotonic display
    /// name (`"Drawn AOI #N"`) as a retained vector layer.
    pub(crate) fn add_drawn_polygon(
        &mut self,
        geometry: GeoJsonGeometry,
    ) -> (VectorLayerId, String, Option<FootprintBounds>) {
        let name = self.stack.alloc_drawn_aoi_name();
        let (id, bounds) = self.stack.push_in_memory_polygon(name.clone(), geometry);
        (id, name, bounds)
    }

    /// Create a fresh empty editable vector layer (with default `name` and
    /// `notes` text columns) ready for boundary authoring.
    pub(crate) fn create_editable_layer(
        &mut self,
        name: Option<String>,
        crs: CrsSpec,
    ) -> VectorLayerId {
        let display_name = name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| self.stack.alloc_drawn_aoi_name());
        let id = VectorLayerId(self.stack.next_id);
        self.stack.next_id = self.stack.next_id.saturating_add(1);
        let palette_idx = id.0.saturating_sub(1) as usize % VECTOR_PALETTE.len();
        let (default_fill_color, default_line_color, default_color_rgb) =
            VECTOR_PALETTE[palette_idx];
        let schema = vec![
            ColumnSchema::new("name", AttributeType::Text),
            ColumnSchema::new("notes", AttributeType::Text),
        ];
        let table = FeatureTable::new_with_schema(crs, Some(display_name.clone()), schema)
            .unwrap_or_else(|_| FeatureTable::empty());
        let table = Arc::new(table);
        let mesh = Arc::new(VectorMesh::from_feature_table(
            &table,
            DEFAULT_VECTOR_MAX_CHORD_DEG,
        ));
        self.stack.layers.push(VectorLayer {
            id,
            draft_id: Some(format!("draft-{}", id.0)),
            name: display_name,
            path: PathBuf::new(),
            source_layer_name: None,
            format: VectorFormatKind::DrawnAoi,
            visible: true,
            opacity: 1.0,
            outline_only: false,
            geometry_rev: 1,
            style_rev: 1,
            style: VectorStyle::default(),
            default_fill_color,
            default_line_color,
            default_color_rgb,
            cached_feature_fill_colors: None,
            analytics_color_override: None,
            feature_count: 0,
            polygon_count: 0,
            dirty: false,
            table,
            label_anchors: Vec::new(),
            feature_areas: Arc::from([]),
            mesh,
        });
        self.stack.content_rev = self.stack.content_rev.wrapping_add(1);
        id
    }

    /// Replace the [`FeatureTable`] of `id` after an editing commit (drag
    /// release, feature add/delete, midpoint insertion, attribute edit, or
    /// Undo/Redo), rebuilding [`VectorMesh`], `label_anchors`, style colors,
    /// and any active selection highlight in one pass.
    pub(crate) fn replace_layer_table(
        &mut self,
        id: VectorLayerId,
        table: FeatureTable,
        dirty: bool,
    ) -> bool {
        let Some(layer) = self.stack.layers.iter_mut().find(|l| l.id == id) else {
            return false;
        };
        let feature_count = table.len();
        let polygon_count = table
            .geometries()
            .iter()
            .flatten()
            .filter(|g| {
                matches!(
                    g,
                    GeoJsonGeometry::Polygon(_) | GeoJsonGeometry::MultiPolygon(_)
                )
            })
            .count();
        let table_arc = Arc::new(table);
        let mesh = Arc::new(VectorMesh::from_feature_table(
            &table_arc,
            DEFAULT_VECTOR_MAX_CHORD_DEG,
        ));
        let label_anchors = compute_table_label_anchors(&table_arc);
        let feature_areas = compute_table_areas(&table_arc);
        layer.feature_count = feature_count;
        layer.polygon_count = polygon_count;
        layer.dirty = dirty;
        layer.table = table_arc;
        layer.label_anchors = label_anchors;
        layer.feature_areas = feature_areas;
        layer.mesh = mesh;
        layer.analytics_color_override = None;
        layer.geometry_rev = layer.geometry_rev.saturating_add(1);
        layer.recompute_style_colors();
        self.stack.content_rev = self.stack.content_rev.wrapping_add(1);

        if let Some(sel) = self.selected_feature
            && sel.layer_id == id
        {
            self.selected_feature = None;
            let _ = self.select_feature(Some(sel));
        }
        true
    }

    /// Restore a persisted inline `DrawnAoi` draft from `session.json` or
    /// `.veldmap.json` as a live editable vector layer.
    pub(crate) fn restore_inline_draft(
        &mut self,
        spec: InlineDraftRestoreSpec<'_>,
    ) -> Result<(VectorLayerId, Option<FootprintBounds>), String> {
        self.stack.restore_inline_draft(spec)
    }

    /// Record that `id` was durably written to `path` (`format`), updating its
    /// backing path/format/display name and clearing its dirty flag when
    /// `clear_dirty` is `true` (kept `true` if newer edits landed while an
    /// asynchronous Save As dialog was in flight).
    pub(crate) fn mark_layer_saved(
        &mut self,
        id: VectorLayerId,
        path: PathBuf,
        format: VectorFormatKind,
        clear_dirty: bool,
    ) -> bool {
        let Some(layer) = self.stack.layers.iter_mut().find(|l| l.id == id) else {
            return false;
        };
        layer.path = path.clone();
        layer.draft_id = None;
        layer.format = format;
        layer.name = display_name_from_path(&path);
        layer.source_layer_name = (format == VectorFormatKind::GeoPackage)
            .then(|| layer.table.layer_name().map(str::to_owned))
            .flatten();
        if clear_dirty {
            layer.dirty = false;
        }
        self.stack.content_rev = self.stack.content_rev.wrapping_add(1);
        true
    }

    /// Return `(path, format, dirty, name)` for `id`.
    pub(crate) fn layer_meta(
        &self,
        id: VectorLayerId,
    ) -> Option<(PathBuf, VectorFormatKind, bool, String)> {
        self.stack
            .layers
            .iter()
            .find(|l| l.id == id)
            .map(|l| (l.path.clone(), l.format, l.dirty, l.name.clone()))
    }

    /// Return whether vector layer `id` currently has unsaved boundary edits.
    pub(crate) fn is_layer_dirty(&self, id: VectorLayerId) -> bool {
        self.stack
            .layers
            .iter()
            .find(|l| l.id == id)
            .is_some_and(|l| l.dirty)
    }

    /// Return `true` if any external file-backed vector layer has unsaved
    /// boundary edits.
    pub(crate) fn has_dirty_file_backed_layers(&self) -> bool {
        self.stack
            .layers
            .iter()
            .any(|l| l.dirty && !l.path.as_os_str().is_empty())
    }

    /// Return `true` if any loaded in-memory `DrawnAoi` exceeds the inline
    /// persistence cap (`> 256` features or `> 256 KiB` GeoJSON) and therefore
    /// would not be stored inside `session.json` / `.veldmap.json`.
    pub(crate) fn has_unsaved_drawn_aoi(&self) -> bool {
        self.stack.layers.iter().any(|l| {
            l.format == VectorFormatKind::DrawnAoi
                && l.path.as_os_str().is_empty()
                && l.feature_count > 0
                && VectorLayerStack::can_persist_inline_draft(l).is_none()
        })
    }

    fn is_layer_unpersisted(l: &VectorLayer) -> bool {
        if !l.path.as_os_str().is_empty() {
            l.dirty
        } else {
            l.format == VectorFormatKind::DrawnAoi
                && l.feature_count > 0
                && VectorLayerStack::can_persist_inline_draft(l).is_none()
        }
    }

    /// Return `true` when any loaded vector layer has changes that are NOT
    /// persisted inside `session.json` / `.veldmap.json` (either a dirty
    /// external file-backed vector layer or an oversized `DrawnAoi` exceeding
    /// the inline persistence cap).
    pub(crate) fn has_unpersisted_vector_edits(&self) -> bool {
        self.has_dirty_file_backed_layers() || self.has_unsaved_drawn_aoi()
    }

    /// Display names of all loaded vector layers with unpersisted edits
    /// (dirty external file-backed layers and oversized `DrawnAoi` layers).
    pub(crate) fn unpersisted_vector_names(&self) -> Vec<String> {
        self.stack
            .layers
            .iter()
            .filter(|l| Self::is_layer_unpersisted(l))
            .map(|l| l.name.clone())
            .collect()
    }

    /// First loaded vector layer ID that currently has unpersisted edits
    /// (dirty external file-backed layer or oversized `DrawnAoi`).
    pub(crate) fn first_unpersisted_vector_id(&self) -> Option<VectorLayerId> {
        self.stack
            .layers
            .iter()
            .find(|l| Self::is_layer_unpersisted(l))
            .map(|l| l.id)
    }

    /// Return `true` when non-file-backed vector `id` is either empty or fits
    /// within the inline `session.json` / `.veldmap.json` draft persistence cap.
    pub(crate) fn can_persist_inline(&self, id: VectorLayerId) -> bool {
        self.stack
            .layers
            .iter()
            .find(|l| l.id == id)
            .is_some_and(|l| {
                l.format == VectorFormatKind::DrawnAoi
                    && l.path.as_os_str().is_empty()
                    && (l.feature_count == 0
                        || VectorLayerStack::can_persist_inline_draft(l).is_some())
            })
    }

    /// Return the most recently added vector layer ID, if any.
    pub(crate) fn last_layer_id(&self) -> Option<VectorLayerId> {
        self.stack.layers.last().map(|l| l.id)
    }

    /// Phase 1 shutdown: close the background worker command channel.
    pub(crate) fn begin_shutdown(&mut self) {
        self.io.close_channel();
    }

    /// Phase 3 shutdown: deterministically join the background worker thread.
    pub(crate) fn finish_shutdown(&mut self) {
        self.io.join();
    }
}

#[cfg(test)]
#[path = "vectors_tests.rs"]
mod tests;
