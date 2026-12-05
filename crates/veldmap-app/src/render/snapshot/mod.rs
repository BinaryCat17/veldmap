//! Immutable per-frame draw snapshots decoupled from concrete layer/basemap
//! policy implementations via [`TileCarrierPolicy`].

mod overlay;

use std::collections::HashSet;
use std::sync::Arc;

use veldmap_core::geo::{Camera, VectorMesh};
use veldmap_core::tile::{QuadTileId, QuadtreeConfig, TileKey, VisibleTile, traverse};

use crate::gpu_tiles::{GpuTile, GpuTileCache};

use super::graticule::adaptive_grid_step_deg;

pub use overlay::{
    DrawBandEpoch, DrawBandMathLayer, DrawBandMathMode, DrawDemMosaicLayer, DrawDisplayEpoch,
    DrawDisplayMosaicLayer, DrawOverlayContent, DrawOverlayLayer, DrawOverlayPatch,
    DrawOverlayTrack, DrawQaMaskConfig, DrawScaledPatchSet, DrawScratchBand, DrawScratchMask,
    DrawTemporalCrossFadeLayer, DrawTemporalCrossFadeSource, DrawTemporalDiffLayer,
    DrawTemporalEpochSwipeLayer, OverlayMeshKey, OverlayVertexLayout, ReliefTrackParams,
    WarpPatchSet,
};
pub(super) use overlay::{OverlayPatchSet, WarpPatchSetRef, active_band_cross_fade_patch_sets};

/// Strategy resolving the finest cached GPU carrier tile and composed UV
/// sub-rectangle for a visible quadtree texture tile.
pub trait TileCarrierPolicy {
    fn resolve_carrier(
        &self,
        tex_id: QuadTileId,
        uv_rect: [f32; 4],
        gpu_cache: &mut GpuTileCache,
    ) -> Option<(TileKey, [f32; 4], Arc<GpuTile>)>;
}

/// Grouped inputs for [`DrawSnapshot::build`].
#[derive(Clone, Copy)]
pub struct SnapshotBuildParams<'a> {
    pub camera: Camera,
    pub width_px: u32,
    pub height_px: u32,
    pub pixels_per_point: f32,
    pub show_graticule: bool,
    pub config: &'a QuadtreeConfig,
}

/// Single planetary basemap tile draw entry inside an immutable
/// [`DrawSnapshot`].
#[derive(Clone, Debug)]
pub struct DrawTile {
    pub visible: VisibleTile,
    /// Resolved GPU carrier texture (`None` in Ellipsoid-only mode or before
    /// any coarse ancestor tile has uploaded).
    pub texture: Option<Arc<GpuTile>>,
    /// Final UV sub-rectangle `(u_offset, v_offset, u_scale, v_scale)` in
    /// `texture`'s coordinate space.
    pub uv_rect: [f32; 4],
}

/// Typed GPU buffer cache key for [`DrawVectorLayer`], keeping loaded vector
/// layer IDs strictly separate from transient overlays such as interactive
/// geodesic measurements.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DrawVectorId {
    Layer(u64),
    MeasurementCasing,
    Measurement,
    StacAoi,
    StacFootprints,
    StacHighlight,
    AnalyticsHighlight,
    SelectedFeature,
    EditOverlay,
}

/// Draped GeoJSON / GeoPackage / Shapefile / measurement vector layer drawn in
/// Pass 2 above raster overlays and below the procedural graticule.
#[derive(Clone, Debug)]
pub struct DrawVectorLayer {
    pub id: DrawVectorId,
    /// Monotonic geometry revision: changing this repacks and re-uploads vertex
    /// and index buffers.
    pub geometry_rev: u64,
    /// Monotonic style revision: changing this while `geometry_rev` stays fixed
    /// updates ONLY the slot-1 `4 B/vtx` per-vertex RGBA color buffer via
    /// `queue.write_buffer` in `< 1 ms` without repacking geometry.
    pub style_rev: u64,
    pub opacity: f32,
    /// Polygon fill color as **sRGB RGB (`0.0..=1.0`) + linear alpha (`0.0..=1.0`)**.
    /// RGB channels are converted to linear light once per layer on CPU in
    /// `VectorRenderer::push_uniforms` before writing to the `Rgba8UnormSrgb`
    /// offscreen target. When [`Self::feature_fill_colors`] is `Some`, this
    /// acts as a uniform multiplier (normally `[1.0, 1.0, 1.0, 1.0]`, or alpha
    /// `0.0` in outline-only mode to skip fill draw calls).
    pub fill_color: [f32; 4],
    /// Optional per-feature sRGB RGBA `[r, g, b, a]` fill color table indexed by
    /// `VectorCluster::vertex_feature_ids`. `None` supplies a default opaque
    /// white (`[255, 255, 255, 255]`) slot-1 buffer for unstyled/transient layers.
    pub feature_fill_colors: Option<Arc<Vec<[u8; 4]>>>,
    /// Stroke / point-marker color as **sRGB RGB (`0.0..=1.0`) + linear alpha (`0.0..=1.0`)**.
    /// RGB channels are converted to linear light once per layer on CPU in
    /// `VectorRenderer::push_uniforms` before writing to the `Rgba8UnormSrgb`
    /// offscreen target.
    pub line_color: [f32; 4],
    /// Logical stroke width in points (scaled by `pixels_per_point` on CPU in
    /// `VectorRenderer::push_uniforms` for crisp HiDPI screen-space ribbon outlines).
    pub stroke_width_px: f32,
    /// Optional diagonal screen-space hatch period in logical points (`0.0` =
    /// solid polygon fill; `> 0.0` = hatched fill for AOI / selected footprints).
    pub hatch_spacing_px: f32,
    pub mesh: Arc<VectorMesh>,
}

/// Single Pass-2 transparent WebMercator XYZ overlay tile draw entry carrying a
/// premultiplied-alpha GPU carrier texture.
#[derive(Clone, Debug)]
pub struct DrawXyzOverlayTile {
    pub visible: VisibleTile,
    pub texture: Arc<GpuTile>,
    /// Final UV sub-rectangle `(u_offset, v_offset, u_scale, v_scale)` in
    /// `texture`'s coordinate space.
    pub uv_rect: [f32; 4],
}

/// Ordered Pass-2 transparent WebMercator XYZ tile overlay layer rendered above
/// analytical raster overlays and below draped vectors & graticule (unclipped
/// across split-screen swipe halves as a reference layer).
#[derive(Clone, Debug)]
pub struct DrawXyzOverlayLayer {
    pub opacity: f32,
    pub tiles: Vec<DrawXyzOverlayTile>,
}

/// Immutable per-frame draw snapshot built on the app thread (cached by
/// `(camera_key, scene_generation)` so 120 Hz mouse hover never rebuilds tile
/// lists) and handed to `GlobePaintCallback`.
#[derive(Clone, Debug)]
pub struct DrawSnapshot {
    pub camera: Camera,
    pub tiles: Vec<DrawTile>,
    /// Ordered post-body draped raster overlays rendered bottom-to-top inside
    /// Pass 2 (`depth_stencil_attachment: None`) before Pass-2 XYZ overlays,
    /// vectors, and the procedural graticule.
    pub overlays: Vec<DrawOverlayLayer>,
    /// Ordered Pass-2 transparent WebMercator XYZ tile overlays rendered above
    /// analytical rasters and below vectors & graticule (unclipped across
    /// split-screen swipe halves).
    pub xyz_overlays: Vec<DrawXyzOverlayLayer>,
    /// Ordered draped vector overlays (GeoJSON, geodesic measurements, and
    /// STAC AOI / footprints / highlights) rendered in Pass 2 above raster &
    /// XYZ overlays and below the procedural graticule.
    pub vectors: Vec<DrawVectorLayer>,
    pub grid_cells: u32,
    pub show_graticule: bool,
    pub grid_step_deg: f64,
    pub grid_width_px: f32,
    pub pixels_per_point: f32,
}

impl DrawSnapshot {
    /// Iterator over the texture tile IDs needed by the basemap quadtree paired
    /// with their squared ECEF distance from the camera eye (smaller = closer
    /// to screen center under the nadir camera).
    pub(crate) fn visible_tex_priorities(&self) -> impl Iterator<Item = (QuadTileId, f64)> + '_ {
        let eye = self.camera.eye_ecef();
        self.tiles.iter().map(move |t| {
            (
                t.visible.tex_id,
                t.visible.origin_ecef_m.distance_squared(eye),
            )
        })
    }

    /// Build a draw snapshot and its referenced GPU carrier tile keys from
    /// grouped viewport, camera, graticule, and quadtree parameters plus an
    /// optional ([`TileCarrierPolicy`], [`GpuTileCache`]) pair (`Some` for
    /// textured rendering, `None` for untextured ellipsoid rendering).
    pub fn build(
        params: SnapshotBuildParams<'_>,
        mut carrier: Option<(&dyn TileCarrierPolicy, &mut GpuTileCache)>,
    ) -> (Self, HashSet<TileKey>) {
        let visible = traverse(
            &params.camera,
            params.width_px,
            params.height_px,
            params.config,
        );
        let ppp = f64::from(params.pixels_per_point.max(0.5));
        let height_pt = (f64::from(params.height_px.max(1)) / ppp).max(1.0);
        let m_per_pt = params.camera.metres_per_pixel(height_pt);
        let grid_step_deg = adaptive_grid_step_deg(m_per_pt);
        let grid_width_px = (0.75 * params.pixels_per_point.max(1.0)).clamp(0.65, 3.0);

        let mut tiles = Vec::with_capacity(visible.len());
        let mut carrier_keys = HashSet::new();
        for vis in visible {
            let resolved = carrier.as_mut().and_then(|(policy, gpu_cache)| {
                policy.resolve_carrier(vis.tex_id, vis.uv_rect, gpu_cache)
            });
            let (texture, uv_rect) = match resolved {
                Some((carrier_key, uv_rect, gpu_tile)) => {
                    carrier_keys.insert(carrier_key);
                    (Some(gpu_tile), uv_rect)
                }
                None => (None, vis.uv_rect),
            };
            tiles.push(DrawTile {
                visible: vis,
                texture,
                uv_rect,
            });
        }

        let snapshot = Self {
            camera: params.camera,
            tiles,
            overlays: Vec::new(),
            xyz_overlays: Vec::new(),
            vectors: Vec::new(),
            grid_cells: params.config.grid_cells.max(1),
            show_graticule: params.show_graticule,
            grid_step_deg,
            grid_width_px,
            pixels_per_point: params.pixels_per_point.max(0.5),
        };
        (snapshot, carrier_keys)
    }
}
