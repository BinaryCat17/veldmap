//! Raster overlay draw snapshot payload types (`WarpPatchSet`,
//! `DrawOverlayLayer`, `DrawBandMathLayer`, `DrawTemporalDiffLayer`,
//! `DrawTemporalCrossFadeLayer`) and MRT co-grid compatibility checks.

use std::sync::Arc;

use veldmap_core::geo::Frame;
use veldmap_core::tile::{PixelFormat, SourceId};

use crate::band_math::BandMathFormula;
use crate::colormap::{CategoricalPaletteId, ColormapId};
use crate::gpu_tiles::GpuTile;
use crate::terrain::{ReliefBlendMode, ReliefMode};

use super::super::scratch::ScratchDemand;
use super::super::uniforms::CompositeShaderMode;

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
/// direct overlays, `BandMath` float scratch bands, `SCL` mask scratch passes,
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
/// (`Hillshade`, `Slope`, or `Aspect`) rendered over 56 B contravariant-tangent
/// warp meshes.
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
    pub colormap: ColormapId,
    pub invert_colormap: bool,
}

/// Per-layer rendering track configuration for [`DrawOverlayLayer`].
#[derive(Clone, Debug)]
pub enum DrawOverlayTrack {
    /// Pre-stretched 8-bit `Rgba8UnormSrgb` display composite.
    Display,
    /// Raw `R32Float` scientific data rendered with 8-tap nodata-aware
    /// trilinear filtering, canonical `val * scale + offset` physical scaling,
    /// live linear or `log10` dB stretch, and a 256-entry colormap LUT.
    Scientific {
        scale: f32,
        offset: f32,
        stretch_min: f32,
        stretch_max: f32,
        log10_db: bool,
        colormap: ColormapId,
        invert_colormap: bool,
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

/// Single float input band rasterized into a viewport-sized `R32Float` scratch
/// target for [`DrawBandEpoch`] / [`DrawBandMathLayer`].
#[derive(Clone, Debug)]
pub struct DrawScratchBand {
    pub warp: WarpPatchSet,
    pub scale: f32,
    pub offset: f32,
}

impl DrawScratchBand {
    pub(in crate::render) fn warp_patch_set(&self) -> WarpPatchSetRef<'_> {
        self.warp.as_ref()
    }
}

/// Optional discrete `R8Uint` QA / `SCL` mask rasterized nearest-neighbor into
/// the viewport-sized `R8Uint` scratch target for [`DrawBandEpoch`] /
/// [`DrawBandMathLayer`].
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
    let first = &bands[0].warp;
    if first.patches.is_empty()
        || !first
            .patches
            .iter()
            .all(|p| p.texture.format == PixelFormat::R32Float)
    {
        return false;
    }
    bands[1..].iter().all(|band| {
        let bw = &band.warp;
        first.image_width == bw.image_width
            && first.image_height == bw.image_height
            && first.segments == bw.segments
            && first.patches.len() == bw.patches.len()
            && frames_share_exact_grid(&first.frame, &bw.frame)
            && first.patches.iter().zip(&bw.patches).all(|(p0, p1)| {
                p0.cell_rect == p1.cell_rect && p1.texture.format == PixelFormat::R32Float
            })
    })
}

/// One epoch's float bands (`1..=4` `R32Float`) and optional `R8Uint` `SCL`
/// mask shared by [`DrawBandMathLayer`], [`DrawTemporalDiffLayer`], and
/// [`DrawTemporalCrossFadeSource::BandMathRgb`].
#[derive(Clone, Debug)]
pub struct DrawBandEpoch {
    pub bands: Vec<DrawScratchBand>,
    pub scl: Option<DrawScratchMask>,
}

impl DrawBandEpoch {
    pub(in crate::render) fn has_bands(&self, band_count: usize) -> bool {
        self.bands.len() >= band_count
    }

    pub(in crate::render) fn has_active_scl(&self, scl_mask_enabled: bool) -> bool {
        scl_mask_enabled && self.scl.as_ref().is_some_and(|m| !m.warp.is_empty())
    }

    /// Return whether the first `band_count` float bands share one geodetic
    /// grid, image dimensions, subdivision density, `R32Float` tile format,
    /// and identical patch `cell_rect` list so they can be rasterized in a
    /// single MRT render pass (`2..=4` `R32Float` attachments, fitting
    /// `downlevel_defaults()` `max_color_attachments = 4`).
    pub fn can_use_mrt_for(&self, band_count: usize) -> bool {
        self.has_bands(band_count) && can_bands_use_mrt(&self.bands[..band_count])
    }

    pub(in crate::render) fn active_warp_patch_sets_for(
        &self,
        band_count: usize,
        mrt: bool,
        scl_mask_enabled: bool,
    ) -> impl Iterator<Item = WarpPatchSetRef<'_>> {
        let active = &self.bands[..band_count.min(self.bands.len())];
        let band_limit = if mrt {
            1.min(active.len())
        } else {
            active.len()
        };
        let bands = active
            .iter()
            .take(band_limit)
            .map(DrawScratchBand::warp_patch_set);
        let mask = self
            .scl
            .as_ref()
            .filter(|_| scl_mask_enabled)
            .map(DrawScratchMask::warp_patch_set);
        bands.chain(mask)
    }
}

/// Multi-band screen-space float band-math & RGB composite draw payload.
#[derive(Clone, Debug)]
pub struct DrawBandMathLayer {
    pub formula: BandMathFormula,
    pub colormap: ColormapId,
    pub invert_colormap: bool,
    pub stretch_min: f32,
    pub stretch_max: f32,
    pub rgb_min: [f32; 3],
    pub rgb_max: [f32; 3],
    pub rgb_gamma: f32,
    pub scl_mask_enabled: bool,
    pub scl_mask_bits: u32,
    pub epoch: DrawBandEpoch,
}

impl DrawBandMathLayer {
    /// Return whether `self.epoch` holds all bands required by `self.formula`.
    pub(in crate::render) fn is_ready(&self) -> bool {
        self.epoch.has_bands(self.formula.required_bands())
    }

    /// Active input bands consumed by `self.formula`.
    pub(in crate::render) fn active_bands(&self) -> &[DrawScratchBand] {
        let n = self.formula.required_bands().min(self.epoch.bands.len());
        &self.epoch.bands[..n]
    }

    /// Return whether all active float bands can be rasterized in a single MRT
    /// render pass.
    pub fn can_use_mrt(&self) -> bool {
        self.epoch.can_use_mrt_for(self.formula.required_bands())
    }

    /// Iterate over active warp-mesh patch sets needed for this layer (band 0
    /// only when `mrt` is `true`, otherwise all active float bands, followed by
    /// the `SCL` mask when enabled).
    pub(in crate::render) fn active_warp_patch_sets(
        &self,
        mrt: bool,
    ) -> impl Iterator<Item = WarpPatchSetRef<'_>> {
        self.epoch.active_warp_patch_sets_for(
            self.formula.required_bands(),
            mrt,
            self.scl_mask_enabled,
        )
    }
}

/// One epoch's direct `Rgba8UnormSrgb` warp patches inside a dual-epoch Display
/// RGB cross-fade layer.
pub type DrawDisplayEpoch = WarpPatchSet;

/// Dual-epoch scalar temporal difference draw payload (`formula(B, mask_B) -
/// formula(A, mask_A)`), supporting `N = 1` single-band scientific/SAR
/// passthrough (`formula: None`) and `N = 2` scalar formulas (`dNDVI`, `dNBR`,
/// `dNDWI`, `dRatio`) within `N + 1 <= 4` `R32Float` targets.
#[derive(Clone, Debug)]
pub struct DrawTemporalDiffLayer {
    /// Scalar formula (`None` = single-band passthrough `B0 - A0`).
    pub formula: Option<BandMathFormula>,
    pub colormap: ColormapId,
    pub invert_colormap: bool,
    pub stretch_min: f32,
    pub stretch_max: f32,
    pub scl_mask_enabled: bool,
    pub scl_mask_bits: u32,
    pub epoch_a: DrawBandEpoch,
    pub epoch_b: DrawBandEpoch,
}

impl DrawTemporalDiffLayer {
    pub(in crate::render) fn is_valid_scalar(&self) -> bool {
        self.formula.is_none_or(BandMathFormula::is_scalar)
    }

    pub(in crate::render) fn required_input_bands(&self) -> usize {
        self.formula
            .map_or(1, BandMathFormula::required_bands)
            .clamp(1, 2)
    }

    /// Return whether the formula is scalar and both epochs provide the
    /// required number of input bands.
    pub(in crate::render) fn is_ready(&self) -> bool {
        let n = self.required_input_bands();
        self.is_valid_scalar() && self.epoch_a.has_bands(n) && self.epoch_b.has_bands(n)
    }

    pub(in crate::render) fn shader_mode(&self) -> CompositeShaderMode {
        self.formula.map_or(
            CompositeShaderMode::SingleBandPassthrough,
            CompositeShaderMode::from_formula,
        )
    }

    pub(in crate::render) fn active_warp_patch_sets(
        &self,
        mrt_a: bool,
        mrt_b: bool,
    ) -> impl Iterator<Item = WarpPatchSetRef<'_>> {
        let n = self.required_input_bands();
        self.epoch_a
            .active_warp_patch_sets_for(n, mrt_a, self.scl_mask_enabled)
            .chain(
                self.epoch_b
                    .active_warp_patch_sets_for(n, mrt_b, self.scl_mask_enabled),
            )
    }
}

/// Source track backing a 0%-bleed-through dual-epoch RGB cross-fade layer.
#[derive(Clone, Debug)]
pub enum DrawTemporalCrossFadeSource {
    /// 3-band physical RGB `BandMath` cross-fade (`float_bands = 3`,
    /// `rgba_targets = 1`, optional `SCL`).
    BandMathRgb {
        rgb_min: [f32; 3],
        rgb_max: [f32; 3],
        rgb_gamma: f32,
        scl_mask_enabled: bool,
        scl_mask_bits: u32,
        epoch_a: DrawBandEpoch,
        epoch_b: DrawBandEpoch,
    },
    /// Direct `Display` (`Rgba8UnormSrgb`) cross-fade (`float_bands = 0`,
    /// `needs_u8_mask = false`, `rgba_targets = 2`).
    DirectDisplay {
        epoch_a: DrawDisplayEpoch,
        epoch_b: DrawDisplayEpoch,
    },
}

/// Iterate active warp-mesh patch sets across both epochs of a 3-band
/// `BandMathRgb` cross-fade source, skipping any epoch lacking 3 bands.
pub(in crate::render) fn active_rgb_cross_fade_patch_sets<'a>(
    epoch_a: &'a DrawBandEpoch,
    epoch_b: &'a DrawBandEpoch,
    scl_mask_enabled: bool,
    mrt_a: bool,
    mrt_b: bool,
) -> impl Iterator<Item = WarpPatchSetRef<'a>> {
    let sets_a = epoch_a
        .has_bands(3)
        .then(|| epoch_a.active_warp_patch_sets_for(3, mrt_a, scl_mask_enabled))
        .into_iter()
        .flatten();
    let sets_b = epoch_b
        .has_bands(3)
        .then(|| epoch_b.active_warp_patch_sets_for(3, mrt_b, scl_mask_enabled))
        .into_iter()
        .flatten();
    sets_a.chain(sets_b)
}

/// Dual-epoch RGB cross-fade draw payload (`0.0` = Epoch A, `1.0` = Epoch B)
/// with 0% basemap bleed-through.
#[derive(Clone, Debug)]
pub struct DrawTemporalCrossFadeLayer {
    pub blend_t: f32,
    pub source: DrawTemporalCrossFadeSource,
}

/// One visible `1°×1°` DEM geocell warp-patch set inside [`DrawDemMosaicLayer`].
#[derive(Clone, Debug)]
pub struct DrawDemMosaicGeocell {
    pub warp: WarpPatchSet,
    /// Combined physical elevation-to-metres scale (`band_scale * vertical_to_metres`).
    pub scale: f32,
    /// Physical elevation-to-metres offset (`band_offset * vertical_to_metres`).
    pub offset: f32,
}

/// Multi-geocell analytical DEM mosaic draw payload rendered into `rgba_scratch[0]`
/// (`blend: None`, `+4 B/px`) and composited in one fullscreen pass so natural
/// `PixelIsPoint` `±0.5 px` geocell overlap stays crack-free without
/// double-darkening under Hillshade Multiply.
#[derive(Clone, Debug)]
pub struct DrawDemMosaicLayer {
    /// Shared relief styling across all geocells (`scale` and `offset` are
    /// overridden per geocell via [`DrawDemMosaicGeocell`]).
    pub relief: ReliefTrackParams,
    pub geocells: Vec<DrawDemMosaicGeocell>,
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

/// Direct single-asset or multi-asset scratch-backed overlay draw content.
#[derive(Clone, Debug)]
pub enum DrawOverlayContent {
    Direct {
        track: DrawOverlayTrack,
        warp: WarpPatchSet,
    },
    BandMath(Box<DrawBandMathLayer>),
    TemporalDiff(Box<DrawTemporalDiffLayer>),
    TemporalCrossFade(Box<DrawTemporalCrossFadeLayer>),
    DemMosaic(Box<DrawDemMosaicLayer>),
}

impl DrawOverlayContent {
    pub(in crate::render) fn direct_warp_patch_set(&self) -> Option<WarpPatchSetRef<'_>> {
        match self {
            Self::Direct { warp, .. } => Some(warp.as_ref()),
            Self::BandMath(_)
            | Self::TemporalDiff(_)
            | Self::TemporalCrossFade(_)
            | Self::DemMosaic(_) => None,
        }
    }

    pub(in crate::render) const fn uses_scratch_passes(&self) -> bool {
        !matches!(self, Self::Direct { .. })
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
        match &self.content {
            DrawOverlayContent::Direct { .. } => ScratchDemand::NONE,
            DrawOverlayContent::BandMath(bm) => {
                if !bm.is_ready() {
                    return ScratchDemand::NONE;
                }
                ScratchDemand {
                    float_bands: bm.formula.required_bands().min(4),
                    needs_u8_mask: bm.epoch.has_active_scl(bm.scl_mask_enabled),
                    rgba_targets: 0,
                }
            }
            DrawOverlayContent::TemporalDiff(diff) => {
                if !diff.is_ready() {
                    return ScratchDemand::NONE;
                }
                let n = diff.required_input_bands();
                let needs_u8_mask = diff.epoch_a.has_active_scl(diff.scl_mask_enabled)
                    || diff.epoch_b.has_active_scl(diff.scl_mask_enabled);
                ScratchDemand {
                    float_bands: (n + 1).min(4),
                    needs_u8_mask,
                    rgba_targets: 0,
                }
            }
            DrawOverlayContent::TemporalCrossFade(cf) => match &cf.source {
                DrawTemporalCrossFadeSource::BandMathRgb {
                    scl_mask_enabled,
                    epoch_a,
                    epoch_b,
                    ..
                } => {
                    if !epoch_a.has_bands(3) && !epoch_b.has_bands(3) {
                        return ScratchDemand::NONE;
                    }
                    let needs_u8_mask = epoch_a.has_active_scl(*scl_mask_enabled)
                        || epoch_b.has_active_scl(*scl_mask_enabled);
                    ScratchDemand {
                        float_bands: 3,
                        needs_u8_mask,
                        rgba_targets: 1,
                    }
                }
                DrawTemporalCrossFadeSource::DirectDisplay { epoch_a, epoch_b } => {
                    if epoch_a.is_empty() && epoch_b.is_empty() {
                        return ScratchDemand::NONE;
                    }
                    ScratchDemand {
                        float_bands: 0,
                        needs_u8_mask: false,
                        rgba_targets: 2,
                    }
                }
            },
            DrawOverlayContent::DemMosaic(dm) => {
                if !dm.has_patches() {
                    return ScratchDemand::NONE;
                }
                ScratchDemand {
                    float_bands: 0,
                    needs_u8_mask: false,
                    rgba_targets: 1,
                }
            }
        }
    }
}
