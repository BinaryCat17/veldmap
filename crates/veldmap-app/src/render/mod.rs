//! Offscreen `wgpu` WGS84 quadtree globe renderer decoupled from `egui`.
//!
//! Renders per-tile CPU `f64` RTC quadtree meshes (textured sRGB basemap or
//! untextured WGS84 ellipsoid shading) in Pass 1 (`Rgba8UnormSrgb` +
//! `Depth32Float` Reverse-Z), followed by segmented depth-less Pass 2 post-body
//! rendering in exact painter's order: direct display / scientific (`R32Float`)
//! / categorical (`R8Uint`/`R16Uint`) / analytical terrain relief (`R32Float`
//! 56 B contravariant-tangent) raster warp meshes, multi-asset
//! screen-space `BandMath` + `QA` masking, dual-epoch `TemporalDiff`
//! (`band_math_reduce.wgsl`) and `TemporalCrossFade` (backed by the lazy shared
//! `R32Float` + `R8Uint` + `Rgba8UnormSrgb` `ScratchTargetPool` with co-grid
//! MRT & clamped scissor bounds), split-screen swipe curtain scissor clipping
//! ([`SwipeRenderState`]), draped GeoJSON / measurement / STAC AOI & HiDPI
//! ribbon/hatch vector overlays, and the post-overlay procedural `fwidth()`
//! graticule, supports clean-frame `COPY_SRC` offscreen PNG readback
//! ([`OffscreenReadback`]), and composites 1:1 with `FilterMode::Nearest` onto
//! `egui_wgpu`'s target format via `view_formats`.

mod bind_groups;
mod globe;
mod graticule;
mod mesh;
mod mesh_cache;
mod overlay;
mod palette_cache;
mod pipelines;
mod readback;
mod scissor;
mod scratch;
mod snapshot;
mod swipe;
mod uniforms;
mod vector;
mod vector_pack;
mod viewport;

#[cfg(any(test, feature = "test-support"))]
pub use crate::colormap::{CategoricalPaletteId, ColormapId};
#[cfg(any(test, feature = "test-support"))]
pub use crate::terrain::{ReliefBlendMode, ReliefMode};
pub use bind_groups::TileBindGroupCache;
pub use globe::GlobeRenderer;
pub use readback::OffscreenReadback;
#[cfg(any(test, feature = "test-support"))]
pub use scissor::compute_band_math_scissor_rect;
pub(crate) use scratch::{ScratchDemand, estimate_viewport_target_vram_bytes};
#[cfg(any(test, feature = "test-support"))]
pub use snapshot::DrawTile;
pub use snapshot::{
    DrawBandEpoch, DrawBandMathLayer, DrawBandMathMode, DrawDemMosaicLayer, DrawDisplayEpoch,
    DrawDisplayMosaicLayer, DrawOverlayContent, DrawOverlayLayer, DrawOverlayPatch,
    DrawOverlayTrack, DrawQaMaskConfig, DrawScaledPatchSet, DrawScratchBand, DrawScratchMask,
    DrawSnapshot, DrawTemporalCrossFadeLayer, DrawTemporalCrossFadeSource, DrawTemporalDiffLayer,
    DrawTemporalEpochSwipeLayer, DrawVectorId, DrawVectorLayer, DrawXyzOverlayLayer,
    DrawXyzOverlayTile, OverlayMeshKey, OverlayVertexLayout, ReliefTrackParams,
    SnapshotBuildParams, TileCarrierPolicy, WarpPatchSet,
};
pub use swipe::{SwipeRenderState, snap_split_x};
pub(crate) use swipe::{SwipeSide, swipe_excluded_side_at_divider};
#[cfg(any(test, feature = "test-support"))]
pub use uniforms::{UNIFORM_LAYOUT_SPECS, UniformLayoutSpec};
pub use viewport::RenderParams;

/// Native desktop primary `wgpu` backends (Vulkan, DX12, Metal), explicitly
/// excluding OpenGL/GLES and WebGPU.
const NATIVE_PRIMARY_BACKENDS: wgpu::Backends =
    wgpu::Backends::PRIMARY.difference(wgpu::Backends::BROWSER_WEBGPU);

/// Restrict environment-resolved `wgpu` backends to native desktop primary
/// backends (`Vulkan`, `DX12`, `Metal`), warning when unsupported entries are
/// ignored or when falling back.
pub fn clamp_to_primary_backends(backends: wgpu::Backends) -> wgpu::Backends {
    let unsupported = backends - NATIVE_PRIMARY_BACKENDS;
    if !unsupported.is_empty() {
        tracing::warn!(
            ?unsupported,
            "Ignoring unsupported WGPU_BACKEND entries (only Vulkan, DX12, and Metal are supported)"
        );
    }
    let primary = backends & NATIVE_PRIMARY_BACKENDS;
    if primary.is_empty() {
        tracing::warn!(
            "WGPU_BACKEND selected no supported backends; falling back to native primary backends"
        );
        NATIVE_PRIMARY_BACKENDS
    } else {
        primary
    }
}

/// Embedded WGSL source for the quadtree globe body and procedural graticule.
pub const GLOBE_WGSL: &str = concat!(
    include_str!("../shaders/camera_common.wgsl"),
    "\n",
    include_str!("../shaders/globe.wgsl"),
);
/// Embedded WGSL source for depth-less Pass-2 transparent WebMercator XYZ tile
/// overlays (premultiplied alpha, skirt-free `surface_indices`).
pub const XYZ_OVERLAY_WGSL: &str = concat!(
    include_str!("../shaders/camera_common.wgsl"),
    "\n",
    include_str!("../shaders/xyz_overlay.wgsl"),
);
/// Embedded WGSL source for depth-less post-body display raster overlay warp meshes.
pub const OVERLAY_WGSL: &str = concat!(
    include_str!("../shaders/camera_common.wgsl"),
    "\n",
    include_str!("../shaders/overlay.wgsl"),
    "\n",
    include_str!("../shaders/warp_vertex_common.wgsl"),
);
/// Embedded WGSL source for depth-less post-body scientific (`R32Float`) raster overlays.
pub const OVERLAY_SCIENTIFIC_WGSL: &str = concat!(
    include_str!("../shaders/camera_common.wgsl"),
    "\n",
    include_str!("../shaders/palette_common.wgsl"),
    "\n",
    include_str!("../shaders/float_common.wgsl"),
    "\n",
    include_str!("../shaders/r32f_common.wgsl"),
    "\n",
    include_str!("../shaders/overlay_scientific.wgsl"),
    "\n",
    include_str!("../shaders/warp_vertex_common.wgsl"),
);
/// Embedded WGSL source for depth-less post-body lossless scientific (`R16Uint`) raster overlays.
pub const OVERLAY_SCIENTIFIC_U16_WGSL: &str = concat!(
    include_str!("../shaders/camera_common.wgsl"),
    "\n",
    include_str!("../shaders/palette_common.wgsl"),
    "\n",
    include_str!("../shaders/float_common.wgsl"),
    "\n",
    include_str!("../shaders/r16u_common.wgsl"),
    "\n",
    include_str!("../shaders/overlay_scientific_u16.wgsl"),
    "\n",
    include_str!("../shaders/warp_vertex_common.wgsl"),
);
/// Embedded WGSL source for depth-less post-body categorical (`R8Uint`/`R16Uint`) raster overlays.
pub const OVERLAY_CATEGORICAL_WGSL: &str = concat!(
    include_str!("../shaders/camera_common.wgsl"),
    "\n",
    include_str!("../shaders/palette_common.wgsl"),
    "\n",
    include_str!("../shaders/uint_common.wgsl"),
    "\n",
    include_str!("../shaders/overlay_categorical.wgsl"),
    "\n",
    include_str!("../shaders/warp_vertex_common.wgsl"),
);
/// Embedded WGSL source for depth-less post-body analytical terrain relief
/// (`R32Float`, 56 B contravariant-tangent warp meshes).
pub const OVERLAY_RELIEF_WGSL: &str = concat!(
    include_str!("../shaders/camera_common.wgsl"),
    "\n",
    include_str!("../shaders/palette_common.wgsl"),
    "\n",
    include_str!("../shaders/float_common.wgsl"),
    "\n",
    include_str!("../shaders/r32f_common.wgsl"),
    "\n",
    include_str!("../shaders/overlay_relief.wgsl"),
);
/// Embedded WGSL source for fullscreen quiet-NaN scratch target initialization.
pub const SCRATCH_NAN_FILL_WGSL: &str = concat!(
    include_str!("../shaders/fullscreen_pos_vs.wgsl"),
    "\n",
    include_str!("../shaders/scratch_nan_fill.wgsl"),
);
/// Embedded WGSL source for single-band `R32Float` Band Math scratch rasterization.
pub const BAND_MATH_SCRATCH_WGSL: &str = concat!(
    include_str!("../shaders/camera_common.wgsl"),
    "\n",
    include_str!("../shaders/float_common.wgsl"),
    "\n",
    include_str!("../shaders/r32f_common.wgsl"),
    "\n",
    include_str!("../shaders/band_math_scratch.wgsl"),
    "\n",
    include_str!("../shaders/warp_vertex_common.wgsl"),
);
/// Embedded WGSL source for single-band lossless `R16Uint` Band Math scratch rasterization.
pub const BAND_MATH_SCRATCH_U16_WGSL: &str = concat!(
    include_str!("../shaders/camera_common.wgsl"),
    "\n",
    include_str!("../shaders/float_common.wgsl"),
    "\n",
    include_str!("../shaders/r16u_common.wgsl"),
    "\n",
    include_str!("../shaders/band_math_scratch_u16.wgsl"),
    "\n",
    include_str!("../shaders/warp_vertex_common.wgsl"),
);
/// Embedded WGSL source for 2..=4 attachment MRT `R32Float` Band Math scratch rasterization.
pub const BAND_MATH_SCRATCH_MRT_WGSL: &str = concat!(
    include_str!("../shaders/camera_common.wgsl"),
    "\n",
    include_str!("../shaders/float_common.wgsl"),
    "\n",
    include_str!("../shaders/r32f_common.wgsl"),
    "\n",
    include_str!("../shaders/band_math_scratch_mrt.wgsl"),
    "\n",
    include_str!("../shaders/warp_vertex_common.wgsl"),
);
/// Embedded WGSL source for 2..=4 attachment MRT lossless `R16Uint` Band Math scratch rasterization.
pub const BAND_MATH_SCRATCH_MRT_U16_WGSL: &str = concat!(
    include_str!("../shaders/camera_common.wgsl"),
    "\n",
    include_str!("../shaders/float_common.wgsl"),
    "\n",
    include_str!("../shaders/r16u_common.wgsl"),
    "\n",
    include_str!("../shaders/band_math_scratch_mrt_u16.wgsl"),
    "\n",
    include_str!("../shaders/warp_vertex_common.wgsl"),
);
/// Embedded WGSL source for nearest-neighbor boolean `R8Uint` QA mask scratch rasterization.
pub const BAND_MATH_MASK_WGSL: &str = concat!(
    include_str!("../shaders/camera_common.wgsl"),
    "\n",
    include_str!("../shaders/uint_common.wgsl"),
    "\n",
    include_str!("../shaders/band_math_mask.wgsl"),
    "\n",
    include_str!("../shaders/warp_vertex_common.wgsl"),
);
/// Embedded WGSL source for Epoch A scalar reduction in dual-epoch temporal diffing.
pub const BAND_MATH_REDUCE_WGSL: &str = concat!(
    include_str!("../shaders/fullscreen_pos_vs.wgsl"),
    "\n",
    include_str!("../shaders/float_common.wgsl"),
    "\n",
    include_str!("../shaders/band_math_common.wgsl"),
    "\n",
    include_str!("../shaders/band_math_reduce.wgsl"),
);
/// Embedded WGSL source for fullscreen screen-space Band Math (`BandExpr` / RGB) compositing.
pub const BAND_MATH_COMPOSITE_WGSL: &str = concat!(
    include_str!("../shaders/fullscreen_pos_vs.wgsl"),
    "\n",
    include_str!("../shaders/float_common.wgsl"),
    "\n",
    include_str!("../shaders/palette_common.wgsl"),
    "\n",
    include_str!("../shaders/band_math_common.wgsl"),
    "\n",
    include_str!("../shaders/band_math_composite.wgsl"),
);
/// Embedded WGSL source for fullscreen `Rgba8UnormSrgb` scratch presentation
/// (`Rgba0Passthrough`, `Rgba0Multiply`, `RgbaCrossFade`).
pub const SCRATCH_PRESENT_WGSL: &str = concat!(
    include_str!("../shaders/fullscreen_pos_vs.wgsl"),
    "\n",
    include_str!("../shaders/scratch_present.wgsl"),
);
/// Embedded WGSL source for depth-less post-body draped vector geometry.
pub const VECTOR_WGSL: &str = concat!(
    include_str!("../shaders/camera_common.wgsl"),
    "\n",
    include_str!("../shaders/vector.wgsl"),
);
/// Embedded WGSL source for 1:1 nearest-neighbor offscreen compositing.
pub const COMPOSITE_WGSL: &str = include_str!("../shaders/composite.wgsl");

/// Canonical registry of all WGSL shaders for automatic `naga` SPV/HLSL/MSL
/// codegen, uniform layout parity, and pipeline resource limit validation.
#[cfg(any(test, feature = "test-support"))]
pub const ALL_SHADERS: &[(&str, &str)] = &[
    ("globe.wgsl", GLOBE_WGSL),
    ("xyz_overlay.wgsl", XYZ_OVERLAY_WGSL),
    ("overlay.wgsl", OVERLAY_WGSL),
    ("overlay_scientific.wgsl", OVERLAY_SCIENTIFIC_WGSL),
    ("overlay_scientific_u16.wgsl", OVERLAY_SCIENTIFIC_U16_WGSL),
    ("overlay_categorical.wgsl", OVERLAY_CATEGORICAL_WGSL),
    ("overlay_relief.wgsl", OVERLAY_RELIEF_WGSL),
    ("vector.wgsl", VECTOR_WGSL),
    ("composite.wgsl", COMPOSITE_WGSL),
    ("scratch_nan_fill.wgsl", SCRATCH_NAN_FILL_WGSL),
    ("band_math_scratch.wgsl", BAND_MATH_SCRATCH_WGSL),
    ("band_math_scratch_u16.wgsl", BAND_MATH_SCRATCH_U16_WGSL),
    ("band_math_scratch_mrt.wgsl", BAND_MATH_SCRATCH_MRT_WGSL),
    (
        "band_math_scratch_mrt_u16.wgsl",
        BAND_MATH_SCRATCH_MRT_U16_WGSL,
    ),
    ("band_math_mask.wgsl", BAND_MATH_MASK_WGSL),
    ("band_math_reduce.wgsl", BAND_MATH_REDUCE_WGSL),
    ("band_math_composite.wgsl", BAND_MATH_COMPOSITE_WGSL),
    ("scratch_present.wgsl", SCRATCH_PRESENT_WGSL),
];

/// Deep-space clear color in exact linear RGB (`#0B1320` in sRGB).
const CLEAR_COLOR_LINEAR: wgpu::Color = wgpu::Color {
    r: 0.003_347,
    g: 0.006_512,
    b: 0.014_444,
    a: 1.0,
};

#[cfg(test)]
mod tests {
    use super::{NATIVE_PRIMARY_BACKENDS, clamp_to_primary_backends};

    #[test]
    fn clamps_backends_to_primary_and_falls_back_when_empty() {
        assert_eq!(
            clamp_to_primary_backends(wgpu::Backends::VULKAN),
            wgpu::Backends::VULKAN
        );
        assert_eq!(
            clamp_to_primary_backends(wgpu::Backends::VULKAN | wgpu::Backends::GL),
            wgpu::Backends::VULKAN
        );
        assert_eq!(
            clamp_to_primary_backends(wgpu::Backends::GL | wgpu::Backends::BROWSER_WEBGPU),
            NATIVE_PRIMARY_BACKENDS
        );
        assert_eq!(
            clamp_to_primary_backends(wgpu::Backends::empty()),
            NATIVE_PRIMARY_BACKENDS
        );
    }
}
