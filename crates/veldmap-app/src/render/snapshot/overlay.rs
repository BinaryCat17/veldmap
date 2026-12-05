//! Raster overlay draw snapshot payload types (`WarpPatchSet`,
//! `DrawOverlayLayer`, `DrawBandMathLayer`, `DrawTemporalDiffLayer`,
//! `DrawTemporalCrossFadeLayer`) and MRT co-grid compatibility checks.

use std::sync::Arc;

use veldmap_core::expr::{CompiledBandExpr, DiffSign};
use veldmap_core::geo::Frame;
use veldmap_core::tile::{PixelFormat, SourceId};

use crate::band_math::BandMathMode;
use crate::colormap::{CategoricalPaletteId, ColormapId};
use crate::gpu_tiles::GpuTile;
use crate::terrain::{ReliefBlendMode, ReliefMode};

use super::super::scratch::ScratchDemand;

/// Vertex buffer layout tag embedded in [`OverlayMeshKey`] so 32 B standard
/// warp-mesh buffers and 56 B contravariant-tangent DEM relief buffers never
/// alias in `OverlayMeshPool` and account exact vertex bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum OverlayVertexLayout {
    #[default]
    Standard,
    Relief,
}

impl OverlayVertexLayout {
    pub(in crate::render) const fn vertex_bytes(self) -> usize {
        match self {
            Self::Standard => 32,
            Self::Relief => 56,
        }
    }
}

/// Cache identity for an uploaded overlay cell warp-mesh vertex buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct OverlayMeshKey {
    pub source: SourceId,
    pub relaid: u64,
    pub level: u8,
    pub x: u32,
    pub y: u32,
    pub layout: OverlayVertexLayout,
}

/// Single draped raster overlay warp-mesh cell inside [`DrawOverlayLayer`].
///
/// Vertex geometry is built lazily on GPU mesh-cache miss inside
/// `OverlayRenderer::prepare_resources` from the parent layer's [`Frame`] and
/// uniform per-level `segments`.
#[derive(Clone, Debug)]
pub struct DrawOverlayPatch {
    pub mesh_key: OverlayMeshKey,
    /// Pixel rectangle `[x0, y0, x1, y1]` in base-image coordinates.
    pub cell_rect: [f64; 4],
    /// Carrier UV sub-rectangle `(u_offset, v_offset, u_scale, v_scale)`.
    pub uv_rect: [f32; 4],
    /// Pyramid level of `texture` (`0` = native base pixels; used by relief
    /// shaders to scale texel derivatives by `2^(-carrier_level)`).
    pub carrier_level: u8,
    pub texture: Arc<GpuTile>,
}

/// Owned warp-mesh geometry descriptor and visible patch list shared across
/// direct overlays, `BandMath` float scratch bands, `QA` mask scratch passes,
/// and direct Display RGB cross-fade epochs.
#[derive(Clone, Debug)]
pub struct WarpPatchSet {
    pub frame: Arc<Frame>,
    pub image_width: u32,
    pub image_height: u32,
    pub segments: u32,
    pub patches: Vec<DrawOverlayPatch>,
}

impl WarpPatchSet {
    pub(in crate::render) fn as_ref(&self) -> WarpPatchSetRef<'_> {
        WarpPatchSetRef {
            frame: &self.frame,
            image_width: self.image_width,
            image_height: self.image_height,
            segments: self.segments,
            patches: &self.patches,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.patches.is_empty()
    }
}

/// Borrowed view of [`WarpPatchSet`] shared across warp-mesh caching and
/// projected-AABB scissor calculations.
#[derive(Clone, Copy)]
pub(in crate::render) struct WarpPatchSetRef<'a> {
    pub(in crate::render) frame: &'a Frame,
    pub(in crate::render) image_width: u32,
    pub(in crate::render) image_height: u32,
    pub(in crate::render) segments: u32,
    pub(in crate::render) patches: &'a [DrawOverlayPatch],
}

/// Parameters for an analytical `R32Float` DEM/DSM terrain relief track
/// (`Hillshade`, `Slope`, `Aspect`, or `Elevation`) rendered over 56 B
/// contravariant-tangent warp meshes.
#[derive(Clone, Copy, Debug)]
pub struct ReliefTrackParams {
    pub scale: f32,
    pub offset: f32,
    pub mode: ReliefMode,
    pub blend_mode: ReliefBlendMode,
    pub sun_azimuth_deg: f32,
    pub sun_altitude_deg: f32,
    pub z_factor: f32,
    pub slope_max_deg: f32,
    pub elev_min_m: f32,
    pub elev_max_m: f32,
    pub colormap: ColormapId,
    pub invert_colormap: bool,
}

/// Per-layer rendering track configuration for [`DrawOverlayLayer`].
#[derive(Clone, Debug)]
pub enum DrawOverlayTrack {
    /// Pre-stretched 8-bit `Rgba8UnormSrgb` display composite.
    Display,
    /// Raw `R32Float` or lossless `R16Uint` scientific data rendered with 8-tap
    /// nodata-aware trilinear filtering, canonical `val * scale + offset`
    /// physical scaling, live linear or `log10` dB stretch, and a 256-entry
    /// colormap LUT.
    Scientific {
        scale: f32,
        offset: f32,
        stretch_min: f32,
        stretch_max: f32,
        log10_db: bool,
        colormap: ColormapId,
        invert_colormap: bool,
        /// Active 16-bit unsigned nodata sentinel for lossless `R16Uint` tiles
        /// (`None` for `R32Float` or `R16Uint` without declared nodata).
        nodata_u16: Option<u16>,
    },
    /// Discrete `R8Uint` / `R16Uint` categorical class or QA bitmask layer
    /// rendered with exact nearest-neighbor sampling and a class palette LUT.
    Categorical {
        source: SourceId,
        palette: CategoricalPaletteId,
        custom_color_map: Option<Arc<[[u8; 4]]>>,
        nodata_value: Option<u32>,
    },
    /// Analytical `R32Float` DEM/DSM terrain relief (Hillshade, Slope, or
    /// Aspect) rendered over 56 B contravariant-tangent warp meshes.
    Relief(ReliefTrackParams),
}

/// Warp-mesh geometry paired with linear physical `val * scale + offset`
/// parameters (plus optional `u16` nodata sentinel for lossless `R16Uint`
/// optical tiles), shared by multi-geocell [`DrawDemMosaicLayer`] and single-
/// or multi-piece [`DrawScratchBand`] inputs.
#[derive(Clone, Debug)]
pub struct DrawScaledPatchSet {
    pub warp: WarpPatchSet,
    pub scale: f32,
    pub offset: f32,
    /// Active 16-bit unsigned nodata sentinel for lossless `R16Uint` tiles
    /// (`None` for `R32Float` or `R16Uint` without declared nodata).
    pub nodata_u16: Option<u16>,
}

/// Single float or lossless `R16Uint` input band rasterized into a
/// viewport-sized `R32Float` scratch target for [`DrawBandEpoch`] /
/// [`DrawBandMathLayer`].
///
/// Single-asset bands carry 1 piece (eligible for the co-grid MRT fast path);
/// multi-geocell operands such as `COP-DEM GLO-30` in `CHM` carry `N` pieces
/// drawn sequentially into the band's `R32Float` scratch target (`blend: None`).
#[derive(Clone, Debug)]
pub struct DrawScratchBand {
    pub pieces: Vec<DrawScaledPatchSet>,
}

impl DrawScratchBand {
    #[cfg(any(test, feature = "test-support"))]
    pub fn new(warp: WarpPatchSet, scale: f32, offset: f32) -> Self {
        Self::new_with_nodata(warp, scale, offset, None)
    }

    pub fn new_with_nodata(
        warp: WarpPatchSet,
        scale: f32,
        offset: f32,
        nodata_u16: Option<u16>,
    ) -> Self {
        Self {
            pieces: vec![DrawScaledPatchSet {
                warp,
                scale,
                offset,
                nodata_u16,
            }],
        }
    }

    pub fn from_pieces(pieces: Vec<DrawScaledPatchSet>) -> Self {
        Self { pieces }
    }

    pub(in crate::render) fn single_piece(&self) -> Option<&DrawScaledPatchSet> {
        match self.pieces.as_slice() {
            [only] => Some(only),
            _ => None,
        }
    }

    pub(in crate::render) fn warp_patch_sets(&self) -> impl Iterator<Item = WarpPatchSetRef<'_>> {
        self.pieces
            .iter()
            .filter(|p| !p.warp.is_empty())
            .map(|p| p.warp.as_ref())
    }
}

/// GPU QA mask evaluation parameters passed to `band_math_mask.wgsl`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DrawQaMaskConfig {
    pub enabled: bool,
    /// `0` = `ClassIndexMask` (ESA `SCL`), `1` = `BitfieldMask` (Landsat `QA_PIXEL`).
    pub gpu_mode: u32,
    pub mask_bits: u32,
    /// Subset of `mask_bits` eligible for morphological cloud-edge dilation and
    /// in-footprint scalar QA matte (strips swath-border `SCL = 0` / Fill bit `0`).
    pub dilate_mask_bits: u32,
    /// Native-resolution (`carrier_level == 0`) morphological dilation radius in
    /// QA texels (`0..=2`: `0 / 20 m / 40 m` on Sentinel-2 `SCL`).
    pub dilate_radius_px: u8,
}

/// Optional discrete `R8Uint`/`R16Uint` QA mask rasterized nearest-neighbor into
/// the boolean viewport-sized `R8Uint` scratch target (`0u` clear, `1u` masked).
#[derive(Clone, Debug)]
pub struct DrawScratchMask {
    pub warp: WarpPatchSet,
    pub nodata_value: Option<u32>,
}

impl DrawScratchMask {
    pub(in crate::render) fn warp_patch_set(&self) -> WarpPatchSetRef<'_> {
        self.warp.as_ref()
    }
}

fn frames_share_exact_grid(a: &Arc<Frame>, b: &Arc<Frame>) -> bool {
    if Arc::ptr_eq(a, b) || a == b {
        return true;
    }
    const EPS_DEG: f64 = 1e-10;
    // Check 4 corners plus edge/interior points so distinct projections that
    // happen to share identical corner lat/lons (e.g. EPSG:4326 vs EPSG:3857)
    // never silently batch onto a single warp mesh.
    for (fx, fy) in [
        (0.0, 0.0),
        (1.0, 0.0),
        (0.0, 1.0),
        (1.0, 1.0),
        (0.5, 0.5),
        (0.5, 0.0),
        (0.0, 0.5),
        (0.25, 0.75),
    ] {
        let (la, loa) = a.geodetic(fx, fy);
        let (lb, lob) = b.geodetic(fx, fy);
        if (la - lb).abs() > EPS_DEG || (loa - lob).abs() > EPS_DEG {
            return false;
        }
    }
    true
}

fn can_bands_use_mrt(bands: &[DrawScratchBand]) -> bool {
    if bands.len() < 2 || bands.len() > 4 {
        return false;
    }
    let Some(first_piece) = bands[0].single_piece() else {
        return false;
    };
    let first = &first_piece.warp;
    let Some(shared_fmt) = first.patches.first().map(|p| p.texture.format) else {
        return false;
    };
    if !matches!(shared_fmt, PixelFormat::R32Float | PixelFormat::R16Uint)
        || !first.patches.iter().all(|p| p.texture.format == shared_fmt)
    {
        return false;
    }
    bands[1..].iter().all(|band| {
        let Some(piece) = band.single_piece() else {
            return false;
        };
        let bw = &piece.warp;
        first.image_width == bw.image_width
            && first.image_height == bw.image_height
            && first.segments == bw.segments
            && first.patches.len() == bw.patches.len()
            && frames_share_exact_grid(&first.frame, &bw.frame)
            && first
                .patches
                .iter()
                .zip(&bw.patches)
                .all(|(p0, p1)| p0.cell_rect == p1.cell_rect && p1.texture.format == shared_fmt)
    })
}

/// Borrowed view of either one standalone warp patch set or an MRT batch of
/// `2..=4` co-grid [`DrawScratchBand`]s sharing `bands[0]`'s warp meshes.
#[derive(Clone, Copy)]
pub(in crate::render) enum OverlayPatchSet<'a> {
    Single(WarpPatchSetRef<'a>),
    Mrt {
        bands: &'a [DrawScratchBand],
        first: WarpPatchSetRef<'a>,
    },
}

impl<'a> OverlayPatchSet<'a> {
    pub(in crate::render) fn warp_patch_set(&self) -> WarpPatchSetRef<'a> {
        match self {
            Self::Single(set) => *set,
            Self::Mrt { first, .. } => *first,
        }
    }
}

/// One epoch's float bands (`1..=4` `R32Float`) and optional `R8Uint` `QA`
/// mask shared by [`DrawBandMathLayer`], [`DrawTemporalDiffLayer`], and
/// [`DrawTemporalCrossFadeSource::BandMathRgb`].
#[derive(Clone, Debug)]
pub struct DrawBandEpoch {
    pub bands: Vec<DrawScratchBand>,
    pub qa: Option<DrawScratchMask>,
}

impl DrawBandEpoch {
    pub(in crate::render) fn has_bands(&self, band_count: usize) -> bool {
        self.bands.len() >= band_count
    }

    pub(in crate::render) fn has_active_qa(&self, qa_mask_enabled: bool) -> bool {
        qa_mask_enabled && self.qa.as_ref().is_some_and(|m| !m.warp.is_empty())
    }

    /// Return whether the first `band_count` float bands share one geodetic
    /// grid, image dimensions, subdivision density, `R32Float` tile format,
    /// and identical patch `cell_rect` list so they can be rasterized in a
    /// single MRT render pass (`2..=4` `R32Float` attachments, bounded to the
    /// 4-slot `ScratchTargetPool` MRT budget).
    pub fn can_use_mrt_for(&self, band_count: usize) -> bool {
        self.has_bands(band_count) && can_bands_use_mrt(&self.bands[..band_count])
    }

    pub(in crate::render) fn for_each_patch_set<'a>(
        &'a self,
        band_count: usize,
        mrt: bool,
        qa_mask_enabled: bool,
        visit: &mut impl FnMut(OverlayPatchSet<'a>),
    ) {
        let active = &self.bands[..band_count.min(self.bands.len())];
        if mrt
            && active.len() >= 2
            && let Some(first_piece) = active[0].single_piece()
        {
            visit(OverlayPatchSet::Mrt {
                bands: active,
                first: first_piece.warp.as_ref(),
            });
        } else {
            for band in active {
                for set in band.warp_patch_sets() {
                    visit(OverlayPatchSet::Single(set));
                }
            }
        }
        if let Some(qa) = &self.qa
            && qa_mask_enabled
        {
            visit(OverlayPatchSet::Single(qa.warp_patch_set()));
        }
    }

    pub(in crate::render) fn active_warp_patch_sets_for(
        &self,
        band_count: usize,
        qa_mask_enabled: bool,
    ) -> impl Iterator<Item = WarpPatchSetRef<'_>> {
        let active = &self.bands[..band_count.min(self.bands.len())];
        let bands = active.iter().flat_map(DrawScratchBand::warp_patch_sets);
        let mask = self
            .qa
            .as_ref()
            .filter(|_| qa_mask_enabled)
            .map(DrawScratchMask::warp_patch_set);
        bands.chain(mask)
    }
}

pub(in crate::render) fn active_epochs_patch_sets<'a>(
    epochs: &'a [DrawBandEpoch],
    band_count: usize,
    qa_mask_enabled: bool,
) -> impl Iterator<Item = WarpPatchSetRef<'a>> {
    epochs
        .iter()
        .filter(move |e| e.has_bands(band_count))
        .flat_map(move |e| e.active_warp_patch_sets_for(band_count, qa_mask_enabled))
}

/// Output mode for [`DrawBandMathLayer`] (bounded scalar [`CompiledBandExpr`]
/// or 3-band physical RGB composite).
#[derive(Clone, Debug, PartialEq)]
pub enum DrawBandMathMode {
    Scalar(Box<CompiledBandExpr>),
    Rgb,
}

impl DrawBandMathMode {
    /// Construct a scalar mode wrapping a compiled expression.
    #[must_use]
    pub fn scalar(expr: CompiledBandExpr) -> Self {
        Self::Scalar(Box::new(expr))
    }

    /// Convert a [`BandMathMode`] into the GPU [`DrawBandMathMode`] (falling
    /// back to `b0` passthrough only if an AST somehow failed validation).
    pub(crate) fn from_band_math_mode(mode: &BandMathMode) -> Self {
        match mode {
            BandMathMode::Scalar { expr, .. } => {
                let compiled = expr
                    .compile()
                    .unwrap_or_else(|_| CompiledBandExpr::single_band());
                Self::Scalar(Box::new(compiled))
            }
            BandMathMode::Rgb => Self::Rgb,
        }
    }

    pub const fn required_bands(&self) -> usize {
        match self {
            Self::Scalar(expr) => expr.required_bands(),
            Self::Rgb => 3,
        }
    }

    #[cfg(test)]
    pub const fn is_scalar(&self) -> bool {
        matches!(self, Self::Scalar(_))
    }
}

/// Multi-band screen-space float band-math & RGB composite draw payload.
#[derive(Clone, Debug)]
pub struct DrawBandMathLayer {
    pub mode: DrawBandMathMode,
    pub colormap: ColormapId,
    pub invert_colormap: bool,
    pub stretch_min: f32,
    pub stretch_max: f32,
    pub rgb_min: [f32; 3],
    pub rgb_max: [f32; 3],
    pub rgb_gamma: f32,
    /// When `true` in `DrawBandMathMode::Rgb`, input bands are display-encoded
    /// sRGB (e.g. unscaled `U8` imagery) and require sRGB->linear decoding
    /// before writing to the `Rgba8UnormSrgb` target. When `false`, input bands
    /// are linear physical reflectance written directly into `Rgba8UnormSrgb`.
    pub rgb_input_is_srgb: bool,
    pub qa_mask: DrawQaMaskConfig,
    pub epochs: Vec<DrawBandEpoch>,
}

impl DrawBandMathLayer {
    /// Return whether at least one scene in `self.epochs` holds all bands
    /// required by `self.mode`.
    pub(in crate::render) fn is_ready(&self) -> bool {
        let n = self.mode.required_bands();
        self.epochs.iter().any(|e| e.has_bands(n))
    }

    /// Return whether the primary ready scene's active float bands can be
    /// rasterized in a single MRT render pass.
    #[cfg(any(test, feature = "test-support"))]
    pub fn can_use_mrt(&self) -> bool {
        let n = self.mode.required_bands();
        self.epochs
            .iter()
            .find(|e| e.has_bands(n))
            .is_some_and(|e| e.can_use_mrt_for(n))
    }

    /// Iterate over active warp-mesh patch sets needed for ready scenes in this
    /// layer (all active float bands, followed by the QA mask when enabled).
    pub(in crate::render) fn active_warp_patch_sets(
        &self,
    ) -> impl Iterator<Item = WarpPatchSetRef<'_>> {
        active_epochs_patch_sets(
            &self.epochs,
            self.mode.required_bands(),
            self.qa_mask.enabled,
        )
    }
}

/// One epoch's direct `Rgba8UnormSrgb` warp patches inside a dual-epoch Display
/// RGB cross-fade layer.
pub type DrawDisplayEpoch = WarpPatchSet;

/// Dual-epoch scalar temporal difference draw payload (`expr(B, mask_B) -
/// expr(A, mask_A)` or `Pre - Post` per `diff_sign`), supporting `N = 1..=3`
/// input bands within the 4-slot `R32Float` `ScratchTargetPool` (`N + 1 <= 4`).
#[derive(Clone, Debug)]
pub struct DrawTemporalDiffLayer {
    pub expr: CompiledBandExpr,
    pub diff_sign: DiffSign,
    pub colormap: ColormapId,
    pub invert_colormap: bool,
    pub stretch_min: f32,
    pub stretch_max: f32,
    pub qa_mask: DrawQaMaskConfig,
    pub epoch_a: Vec<DrawBandEpoch>,
    pub epoch_b: Vec<DrawBandEpoch>,
}

impl DrawTemporalDiffLayer {
    pub(in crate::render) fn required_input_bands(&self) -> usize {
        self.expr.required_bands().clamp(1, 3)
    }

    /// Return whether the expression is diffable (`<= 3` bands) and both epochs
    /// have at least one scene providing the required number of input bands.
    pub(in crate::render) fn is_ready(&self) -> bool {
        let n = self.required_input_bands();
        self.expr.is_diffable()
            && self.epoch_a.iter().any(|e| e.has_bands(n))
            && self.epoch_b.iter().any(|e| e.has_bands(n))
    }

    pub(in crate::render) fn active_warp_patch_sets(
        &self,
    ) -> impl Iterator<Item = WarpPatchSetRef<'_>> {
        let n = self.required_input_bands();
        active_epochs_patch_sets(&self.epoch_a, n, self.qa_mask.enabled).chain(
            active_epochs_patch_sets(&self.epoch_b, n, self.qa_mask.enabled),
        )
    }
}

/// Source track backing a 0%-bleed-through dual-epoch cross-fade layer (scalar
/// indices, physical RGB composites, or direct display rasters).
#[derive(Clone, Debug)]
pub enum DrawTemporalCrossFadeSource {
    /// Scalar `BandMath` (`1..=4` `R32Float` input bands + colormap LUT +
    /// optional tri-state `R8Uint` QA mask) cross-fade (`rgba_targets = 2`),
    /// baking Epoch A into `rgba_views[0]` and Epoch B into `rgba_views[1]`
    /// via `ScalarExprBake` and presenting via `scratch_present.wgsl` with QA
    /// matte sentinel decoding.
    BandMathScalar {
        expr: Box<CompiledBandExpr>,
        colormap: ColormapId,
        invert_colormap: bool,
        stretch_min: f32,
        stretch_max: f32,
        qa_mask: DrawQaMaskConfig,
        epoch_a: Vec<DrawBandEpoch>,
        epoch_b: Vec<DrawBandEpoch>,
    },
    /// 3-band physical RGB `BandMath` cross-fade (`float_bands = 3`,
    /// `rgba_targets = 2`, optional tri-state `R8Uint` QA mask), baking Epoch A
    /// into `rgba_views[0]` and Epoch B into `rgba_views[1]` for unified
    /// `scratch_present.wgsl` compositing.
    BandMathRgb {
        rgb_min: [f32; 3],
        rgb_max: [f32; 3],
        rgb_gamma: f32,
        rgb_input_is_srgb: bool,
        qa_mask: DrawQaMaskConfig,
        epoch_a: Vec<DrawBandEpoch>,
        epoch_b: Vec<DrawBandEpoch>,
    },
    /// Direct `Display` (`Rgba8UnormSrgb`) cross-fade (`float_bands = 0`,
    /// `needs_u8_mask = false`, `rgba_targets = 2`).
    DirectDisplay {
        epoch_a: Vec<DrawDisplayEpoch>,
        epoch_b: Vec<DrawDisplayEpoch>,
    },
}

/// Multi-scene `Rgba8UnormSrgb` display mosaic draw payload rendered into
/// `rgba_scratch[0]` (`blend: None`, `+4 B/px`) and composited in one
/// fullscreen pass so overlapping scenes (such as Sentinel-2 `visual` MGRS
/// tiles) never double-blend at `opacity < 1.0`.
#[derive(Clone, Debug)]
pub struct DrawDisplayMosaicLayer {
    pub scenes: Vec<DrawDisplayEpoch>,
}

impl DrawDisplayMosaicLayer {
    pub(in crate::render) fn has_patches(&self) -> bool {
        self.scenes.iter().any(|s| !s.is_empty())
    }

    pub(in crate::render) fn warp_patch_sets(&self) -> impl Iterator<Item = WarpPatchSetRef<'_>> {
        self.scenes
            .iter()
            .filter(|s| !s.is_empty())
            .map(WarpPatchSet::as_ref)
    }
}

/// Iterate active warp-mesh patch sets across both epochs of a `band_count`-band
/// `BandMath` cross-fade source, skipping any scene lacking `band_count` bands.
pub(in crate::render) fn active_band_cross_fade_patch_sets<'a>(
    epoch_a: &'a [DrawBandEpoch],
    epoch_b: &'a [DrawBandEpoch],
    band_count: usize,
    qa_mask_enabled: bool,
) -> impl Iterator<Item = WarpPatchSetRef<'a>> {
    active_epochs_patch_sets(epoch_a, band_count, qa_mask_enabled).chain(active_epochs_patch_sets(
        epoch_b,
        band_count,
        qa_mask_enabled,
    ))
}

/// Dual-epoch RGB cross-fade draw payload (`0.0` = Epoch A, `1.0` = Epoch B)
/// with 0% basemap bleed-through.
#[derive(Clone, Debug)]
pub struct DrawTemporalCrossFadeLayer {
    pub blend_t: f32,
    pub source: DrawTemporalCrossFadeSource,
}

/// Multi-geocell analytical DEM mosaic draw payload rendered into `rgba_scratch[0]`
/// (`blend: None`, `+4 B/px`) and composited in one fullscreen pass so natural
/// `PixelIsPoint` `±0.5 px` geocell overlap stays crack-free without
/// double-darkening under Hillshade Multiply.
#[derive(Clone, Debug)]
pub struct DrawDemMosaicLayer {
    /// Shared relief styling across all geocells (`scale` and `offset` are
    /// overridden per geocell via [`DrawScaledPatchSet`] with combined
    /// elevation-to-metres factors).
    pub relief: ReliefTrackParams,
    pub geocells: Vec<DrawScaledPatchSet>,
}

impl DrawDemMosaicLayer {
    pub(in crate::render) fn has_patches(&self) -> bool {
        self.geocells.iter().any(|g| !g.warp.is_empty())
    }

    pub(in crate::render) fn warp_patch_sets(&self) -> impl Iterator<Item = WarpPatchSetRef<'_>> {
        self.geocells
            .iter()
            .filter(|g| !g.warp.is_empty())
            .map(|g| g.warp.as_ref())
    }
}

/// Dual-epoch intra-layer split-screen swipe payload (`Epoch A` vs `Epoch B`),
/// reusing the exact same shared viewport scratch targets across both halves
/// (`0` extra VRAM, half fill cost per half, 120 Hz drag outside
/// [`super::DrawSnapshot`]).
#[derive(Clone, Debug)]
pub struct DrawTemporalEpochSwipeLayer {
    pub epoch_a: DrawOverlayContent,
    pub epoch_b: DrawOverlayContent,
}

/// Direct single-asset or multi-asset scratch-backed overlay draw content.
#[derive(Clone, Debug)]
pub enum DrawOverlayContent {
    Direct {
        track: DrawOverlayTrack,
        warp: WarpPatchSet,
    },
    DisplayMosaic(Box<DrawDisplayMosaicLayer>),
    BandMath(Box<DrawBandMathLayer>),
    TemporalDiff(Box<DrawTemporalDiffLayer>),
    TemporalCrossFade(Box<DrawTemporalCrossFadeLayer>),
    TemporalEpochSwipe(Box<DrawTemporalEpochSwipeLayer>),
    DemMosaic(Box<DrawDemMosaicLayer>),
}

impl DrawOverlayContent {
    pub(in crate::render) const fn uses_scratch_passes(&self) -> bool {
        !matches!(self, Self::Direct { .. })
    }

    pub(in crate::render) fn for_each_patch_set<'a>(
        &'a self,
        mrt_a: &[bool],
        mrt_b: &[bool],
        mut visit: impl FnMut(OverlayPatchSet<'a>),
    ) {
        self.for_each_patch_set_dyn(mrt_a, mrt_b, &mut visit);
    }

    fn for_each_patch_set_dyn<'a>(
        &'a self,
        mrt_a: &[bool],
        mrt_b: &[bool],
        visit: &mut dyn FnMut(OverlayPatchSet<'a>),
    ) {
        let visit_epochs = |epochs: &'a [DrawBandEpoch],
                            band_count: usize,
                            mrt_flags: &[bool],
                            qa_mask_enabled: bool,
                            visit: &mut dyn FnMut(OverlayPatchSet<'a>)| {
            for (idx, epoch) in epochs.iter().enumerate() {
                if epoch.has_bands(band_count) {
                    let mrt = mrt_flags.get(idx).copied().unwrap_or(false);
                    epoch.for_each_patch_set(band_count, mrt, qa_mask_enabled, &mut |ps| visit(ps));
                }
            }
        };
        match self {
            Self::Direct { warp, .. } => visit(OverlayPatchSet::Single(warp.as_ref())),
            Self::DisplayMosaic(dm) => {
                for set in dm.warp_patch_sets() {
                    visit(OverlayPatchSet::Single(set));
                }
            }
            Self::BandMath(bm) => {
                visit_epochs(
                    &bm.epochs,
                    bm.mode.required_bands(),
                    mrt_a,
                    bm.qa_mask.enabled,
                    visit,
                );
            }
            Self::TemporalDiff(diff) => {
                if diff.is_ready() {
                    let n = diff.required_input_bands();
                    visit_epochs(&diff.epoch_a, n, mrt_a, diff.qa_mask.enabled, visit);
                    visit_epochs(&diff.epoch_b, n, mrt_b, diff.qa_mask.enabled, visit);
                }
            }
            Self::TemporalCrossFade(cf) => match &cf.source {
                DrawTemporalCrossFadeSource::BandMathScalar {
                    expr,
                    qa_mask,
                    epoch_a,
                    epoch_b,
                    ..
                } => {
                    let n = expr.required_bands();
                    visit_epochs(epoch_a, n, mrt_a, qa_mask.enabled, visit);
                    visit_epochs(epoch_b, n, mrt_b, qa_mask.enabled, visit);
                }
                DrawTemporalCrossFadeSource::BandMathRgb {
                    qa_mask,
                    epoch_a,
                    epoch_b,
                    ..
                } => {
                    visit_epochs(epoch_a, 3, mrt_a, qa_mask.enabled, visit);
                    visit_epochs(epoch_b, 3, mrt_b, qa_mask.enabled, visit);
                }
                DrawTemporalCrossFadeSource::DirectDisplay { epoch_a, epoch_b } => {
                    for set in epoch_a.iter().chain(epoch_b.iter()) {
                        if !set.is_empty() {
                            visit(OverlayPatchSet::Single(set.as_ref()));
                        }
                    }
                }
            },
            Self::TemporalEpochSwipe(es) => {
                es.epoch_a.for_each_patch_set_dyn(mrt_a, &[], visit);
                es.epoch_b.for_each_patch_set_dyn(mrt_b, &[], visit);
            }
            Self::DemMosaic(dm) => {
                for set in dm.warp_patch_sets() {
                    visit(OverlayPatchSet::Single(set));
                }
            }
        }
    }

    /// Return the shared viewport [`ScratchDemand`] required for this content
    /// (`ScratchDemand::NONE` for direct overlays).
    pub(in crate::render) fn scratch_requirements(&self) -> ScratchDemand {
        match self {
            Self::Direct { .. } => ScratchDemand::NONE,
            Self::TemporalEpochSwipe(es) => es
                .epoch_a
                .scratch_requirements()
                .merge(es.epoch_b.scratch_requirements()),
            Self::DisplayMosaic(dm) => {
                if dm.has_patches() {
                    ScratchDemand::SINGLE_RGBA
                } else {
                    ScratchDemand::NONE
                }
            }
            Self::BandMath(bm) => {
                let n = bm.mode.required_bands();
                let ready_count = bm.epochs.iter().filter(|e| e.has_bands(n)).count();
                if ready_count == 0 {
                    return ScratchDemand::NONE;
                }
                let needs_u8_mask = bm
                    .epochs
                    .iter()
                    .any(|e| e.has_bands(n) && e.has_active_qa(bm.qa_mask.enabled));
                ScratchDemand::band_math(n, needs_u8_mask, ready_count > 1)
            }
            Self::TemporalDiff(diff) => {
                if !diff.is_ready() {
                    return ScratchDemand::NONE;
                }
                let n = diff.required_input_bands();
                let ready_a_count = diff.epoch_a.iter().filter(|e| e.has_bands(n)).count();
                let ready_b_count = diff.epoch_b.iter().filter(|e| e.has_bands(n)).count();
                let has_a_qa = diff
                    .epoch_a
                    .iter()
                    .any(|e| e.has_bands(n) && e.has_active_qa(diff.qa_mask.enabled));
                let needs_u8_mask = has_a_qa
                    || diff
                        .epoch_b
                        .iter()
                        .any(|e| e.has_bands(n) && e.has_active_qa(diff.qa_mask.enabled));
                ScratchDemand::temporal_diff(
                    n,
                    needs_u8_mask,
                    ready_a_count > 1 && has_a_qa,
                    ready_b_count > 1,
                )
            }
            Self::TemporalCrossFade(cf) => match &cf.source {
                DrawTemporalCrossFadeSource::BandMathScalar {
                    expr,
                    qa_mask,
                    epoch_a,
                    epoch_b,
                    ..
                } => {
                    let n = expr.required_bands();
                    let ready_a = epoch_a.iter().filter(|e| e.has_bands(n)).count();
                    let ready_b = epoch_b.iter().filter(|e| e.has_bands(n)).count();
                    if ready_a == 0 && ready_b == 0 {
                        return ScratchDemand::NONE;
                    }
                    let needs_u8_mask = epoch_a
                        .iter()
                        .chain(epoch_b.iter())
                        .any(|e| e.has_bands(n) && e.has_active_qa(qa_mask.enabled));
                    ScratchDemand::band_math_cross_fade(n, needs_u8_mask)
                }
                DrawTemporalCrossFadeSource::BandMathRgb {
                    qa_mask,
                    epoch_a,
                    epoch_b,
                    ..
                } => {
                    let ready_a = epoch_a.iter().filter(|e| e.has_bands(3)).count();
                    let ready_b = epoch_b.iter().filter(|e| e.has_bands(3)).count();
                    if ready_a == 0 && ready_b == 0 {
                        return ScratchDemand::NONE;
                    }
                    let needs_u8_mask = epoch_a
                        .iter()
                        .chain(epoch_b.iter())
                        .any(|e| e.has_bands(3) && e.has_active_qa(qa_mask.enabled));
                    ScratchDemand::band_math_cross_fade(3, needs_u8_mask)
                }
                DrawTemporalCrossFadeSource::DirectDisplay { epoch_a, epoch_b } => {
                    if epoch_a.iter().all(WarpPatchSet::is_empty)
                        && epoch_b.iter().all(WarpPatchSet::is_empty)
                    {
                        return ScratchDemand::NONE;
                    }
                    ScratchDemand::DUAL_RGBA
                }
            },
            Self::DemMosaic(dm) => {
                if dm.has_patches() {
                    ScratchDemand::SINGLE_RGBA
                } else {
                    ScratchDemand::NONE
                }
            }
        }
    }
}

/// Ordered draped raster overlay layer in painter's order (bottom-to-top).
#[derive(Clone, Debug)]
pub struct DrawOverlayLayer {
    /// Stable per-layer numeric identifier used for split-screen swipe matching.
    pub layer_id: u64,
    pub opacity: f32,
    pub content: DrawOverlayContent,
}

impl DrawOverlayLayer {
    /// Return the shared viewport [`ScratchDemand`] required for this layer
    /// (`ScratchDemand::NONE` for direct overlays).
    pub(in crate::render) fn scratch_requirements(&self) -> ScratchDemand {
        self.content.scratch_requirements()
    }
}
