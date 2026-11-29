//! Depth-less post-body warp-mesh overlay renderer supporting direct `Display`
//! (`Rgba8UnormSrgb`), `Scientific` (`R32Float` 8-tap nodata-trilinear + live
//! linear/dB stretch + colormap), `Categorical` (`R8Uint`/`R16Uint`),
//! analytical `Relief` (`R32Float` 56 B contravariant-tangent Hillshade /
//! Slope / Aspect), multi-geocell `DemMosaic` (`Rgba8UnormSrgb` `blend: None`
//! scratch + single fullscreen Multiply/Alpha composite), multi-asset
//! screen-space `BandMath` (`1..=4` `R32Float` scratch passes with MRT fast
//! path + optional `R8Uint` `SCL` mask + fullscreen composite), and dual-epoch
//! `TemporalDiff` / 0%-bleed-through `TemporalCrossFade` layers.

mod band_math;
mod dem_mosaic;
mod direct;
mod mesh;
mod scratch_epoch;
mod temporal;

use veldmap_core::glam::DVec3;

use crate::clamp_opacity;

use super::bind_groups::TileBindGroupCache;
use super::palette_cache::PaletteCache;
use super::pipelines::OverlayPipelines;
use super::snapshot::{
    DrawOverlayContent, DrawOverlayLayer, DrawSnapshot, DrawTemporalCrossFadeSource,
    OverlayMeshKey, WarpPatchSetRef, active_rgb_cross_fade_patch_sets,
};
use super::swipe::ResolvedSwipe;
use super::uniforms::DynamicUniformArena;

use band_math::{
    CompositeDrawSpec, PreparedBandMath, push_band_math_uniforms, record_composite_draw,
    record_scratch_passes,
};
use dem_mosaic::{PreparedDemMosaic, push_dem_mosaic_uniforms, record_dem_mosaic_scratch_passes};
use direct::{DirectDrawCtx, push_direct_uniforms, record_direct_layer};
use mesh::OverlayMeshPool;
pub(super) use mesh::{OverlayVertex, ReliefVertex};
pub(super) use scratch_epoch::{BandMathPassCtx, begin_color_only_pass};
use scratch_epoch::{BandMathUniformCtx, mrt_tiles_for_bands};
use temporal::{
    PreparedTemporalCrossFade, PreparedTemporalDiff, push_temporal_cross_fade_uniforms,
    push_temporal_diff_uniforms, record_temporal_cross_fade_scratch_passes,
    record_temporal_diff_scratch_passes,
};

fn safe_inv_range(min_v: f32, max_v: f32) -> (f32, f32) {
    let safe_min = if min_v.is_finite() { min_v } else { 0.0 };
    let safe_max = if max_v.is_finite() {
        max_v
    } else {
        safe_min + 1.0
    };
    let span = safe_max - safe_min;
    let inv = if span.is_finite() && span.abs() > 1e-12 {
        1.0 / span
    } else {
        0.0
    };
    (safe_min, inv)
}

fn sanitize_scale_offset(scale: f32, offset: f32) -> (f32, f32) {
    (
        if scale.is_finite() { scale } else { 1.0 },
        if offset.is_finite() { offset } else { 0.0 },
    )
}

/// Typed per-layer MRT decision evaluated once in
/// [`OverlayRenderer::prepare_resources`] and reused in
/// [`OverlayRenderer::push_uniforms`].
#[derive(Clone, Copy, Debug)]
enum LayerMrtPlan {
    None,
    Single(bool),
    Pair(bool, bool),
}

impl LayerMrtPlan {
    fn for_content(content: &DrawOverlayContent) -> Self {
        match content {
            DrawOverlayContent::Direct { .. } => Self::None,
            DrawOverlayContent::BandMath(bm) => Self::Single(bm.can_use_mrt()),
            DrawOverlayContent::TemporalDiff(diff) => {
                let ready = diff.is_ready();
                let n = diff.required_input_bands();
                Self::Pair(
                    ready && diff.epoch_a.can_use_mrt_for(n),
                    ready && diff.epoch_b.can_use_mrt_for(n),
                )
            }
            DrawOverlayContent::TemporalCrossFade(cf) => match &cf.source {
                DrawTemporalCrossFadeSource::BandMathRgb {
                    epoch_a, epoch_b, ..
                } => Self::Pair(
                    epoch_a.has_bands(3) && epoch_a.can_use_mrt_for(3),
                    epoch_b.has_bands(3) && epoch_b.can_use_mrt_for(3),
                ),
                DrawTemporalCrossFadeSource::DirectDisplay { .. } => Self::None,
            },
            DrawOverlayContent::DemMosaic(_) => Self::None,
        }
    }

    const fn single(self) -> Option<bool> {
        match self {
            Self::Single(mrt) => Some(mrt),
            Self::None | Self::Pair(..) => None,
        }
    }

    const fn pair(self) -> Option<(bool, bool)> {
        match self {
            Self::Pair(a, b) => Some((a, b)),
            Self::None | Self::Single(_) => None,
        }
    }
}

/// Prepared per-layer GPU uniform offsets & scissor bounds built once in
/// [`OverlayRenderer::push_uniforms`] and consumed during segmented Pass-2
/// recording.
enum PreparedLayerDraw {
    Direct { patch_offsets: Vec<Option<u32>> },
    BandMath(PreparedBandMath),
    TemporalDiff(PreparedTemporalDiff),
    TemporalCrossFade(PreparedTemporalCrossFade),
    DemMosaic(PreparedDemMosaic),
}

impl PreparedLayerDraw {
    fn composite_spec(&self, viewport: [u32; 2]) -> Option<CompositeDrawSpec> {
        match self {
            Self::Direct { .. } => None,
            Self::BandMath(p) => Some(CompositeDrawSpec {
                scissor: p.scissor,
                composite_offset: p.composite_offset,
                colormap: Some(p.colormap),
                use_rgba_scratch: false,
                multiply_blend: false,
                viewport,
            }),
            Self::TemporalDiff(p) => Some(CompositeDrawSpec {
                scissor: p.scissor,
                composite_offset: p.composite_offset,
                colormap: Some(p.colormap),
                use_rgba_scratch: false,
                multiply_blend: false,
                viewport,
            }),
            Self::TemporalCrossFade(p) => Some(CompositeDrawSpec {
                scissor: p.scissor,
                composite_offset: p.composite_offset,
                colormap: None,
                use_rgba_scratch: true,
                multiply_blend: false,
                viewport,
            }),
            Self::DemMosaic(p) => Some(CompositeDrawSpec {
                scissor: p.scissor,
                composite_offset: p.composite_offset,
                colormap: None,
                use_rgba_scratch: true,
                multiply_blend: p.multiply_blend,
                viewport,
            }),
        }
    }
}

/// Manages shared per-density index buffers, bounded LRU cache of lazily built
/// per-cell RTC warp-mesh vertex buffers, cached 256-entry palette LUT uniform
/// bind groups, and per-frame dynamic uniform offsets for draped raster overlays.
pub(super) struct OverlayRenderer {
    meshes: OverlayMeshPool,
    palettes: PaletteCache,
    /// Reusable per-frame mesh key scratch buffer (avoids per-frame allocation).
    live_keys: Vec<OverlayMeshKey>,
    layer_mrt_plans: Vec<LayerMrtPlan>,
    prepared_layers: Vec<PreparedLayerDraw>,
}

impl OverlayRenderer {
    pub(super) fn new(device: &wgpu::Device, palette_layout: &wgpu::BindGroupLayout) -> Self {
        Self {
            meshes: OverlayMeshPool::new(),
            palettes: PaletteCache::new(device, palette_layout),
            live_keys: Vec::new(),
            layer_mrt_plans: Vec::new(),
            prepared_layers: Vec::new(),
        }
    }

    fn ensure_patch_set_resources(
        &mut self,
        device: &wgpu::Device,
        bind_groups: &mut TileBindGroupCache,
        set: WarpPatchSetRef<'_>,
    ) {
        for patch in set.patches {
            bind_groups.ensure(device, &patch.texture);
            self.meshes.ensure_patch_mesh(device, set, patch);
        }
    }

    fn ensure_band_epoch_resources(
        &mut self,
        device: &wgpu::Device,
        bind_groups: &mut TileBindGroupCache,
        bands: &[super::snapshot::DrawScratchBand],
        scl: Option<&super::snapshot::DrawScratchMask>,
        scl_mask_enabled: bool,
        mrt: bool,
    ) {
        if mrt && bands.len() >= 2 {
            let first_set = bands[0].warp_patch_set();
            for (patch_idx, patch) in first_set.patches.iter().enumerate() {
                if let Some(tiles) = mrt_tiles_for_bands(bands, patch_idx) {
                    bind_groups.ensure_mrt(device, tiles);
                }
                self.meshes.ensure_patch_mesh(device, first_set, patch);
            }
        } else {
            for band in bands {
                self.ensure_patch_set_resources(device, bind_groups, band.warp_patch_set());
            }
        }
        if let Some(scl) = scl
            && scl_mask_enabled
        {
            self.ensure_patch_set_resources(device, bind_groups, scl.warp_patch_set());
        }
    }

    fn account_frame_meshes_and_plans(&mut self, overlays: &[DrawOverlayLayer]) -> usize {
        self.layer_mrt_plans.reserve(overlays.len());
        let mut needed_bytes = 0usize;
        for layer in overlays {
            let plan = LayerMrtPlan::for_content(&layer.content);
            self.layer_mrt_plans.push(plan);
            match &layer.content {
                DrawOverlayContent::Direct { .. } => {
                    if let Some(set) = layer.content.direct_warp_patch_set() {
                        OverlayMeshPool::account_patch_set(
                            set,
                            &mut needed_bytes,
                            &mut self.live_keys,
                        );
                    }
                }
                DrawOverlayContent::BandMath(bm) => {
                    let mrt = plan.single().unwrap_or(false);
                    for set in bm.active_warp_patch_sets(mrt) {
                        OverlayMeshPool::account_patch_set(
                            set,
                            &mut needed_bytes,
                            &mut self.live_keys,
                        );
                    }
                }
                DrawOverlayContent::TemporalDiff(diff) => {
                    if diff.is_ready() {
                        let (mrt_a, mrt_b) = plan.pair().unwrap_or((false, false));
                        for set in diff.active_warp_patch_sets(mrt_a, mrt_b) {
                            OverlayMeshPool::account_patch_set(
                                set,
                                &mut needed_bytes,
                                &mut self.live_keys,
                            );
                        }
                    }
                }
                DrawOverlayContent::TemporalCrossFade(cf) => match &cf.source {
                    DrawTemporalCrossFadeSource::BandMathRgb {
                        scl_mask_enabled,
                        epoch_a,
                        epoch_b,
                        ..
                    } => {
                        let (mrt_a, mrt_b) = plan.pair().unwrap_or((false, false));
                        for set in active_rgb_cross_fade_patch_sets(
                            epoch_a,
                            epoch_b,
                            *scl_mask_enabled,
                            mrt_a,
                            mrt_b,
                        ) {
                            OverlayMeshPool::account_patch_set(
                                set,
                                &mut needed_bytes,
                                &mut self.live_keys,
                            );
                        }
                    }
                    DrawTemporalCrossFadeSource::DirectDisplay { epoch_a, epoch_b } => {
                        OverlayMeshPool::account_patch_set(
                            epoch_a.as_ref(),
                            &mut needed_bytes,
                            &mut self.live_keys,
                        );
                        OverlayMeshPool::account_patch_set(
                            epoch_b.as_ref(),
                            &mut needed_bytes,
                            &mut self.live_keys,
                        );
                    }
                },
                DrawOverlayContent::DemMosaic(dm) => {
                    for set in dm.warp_patch_sets() {
                        OverlayMeshPool::account_patch_set(
                            set,
                            &mut needed_bytes,
                            &mut self.live_keys,
                        );
                    }
                }
            }
        }
        needed_bytes
    }

    fn ensure_layer_resources(
        &mut self,
        device: &wgpu::Device,
        palette_layout: &wgpu::BindGroupLayout,
        bind_groups: &mut TileBindGroupCache,
        layer: &DrawOverlayLayer,
        plan: LayerMrtPlan,
    ) {
        match &layer.content {
            DrawOverlayContent::Direct { track, .. } => {
                self.palettes.ensure(device, palette_layout, track);
                if let Some(set) = layer.content.direct_warp_patch_set() {
                    self.ensure_patch_set_resources(device, bind_groups, set);
                }
            }
            DrawOverlayContent::BandMath(bm) => {
                self.palettes
                    .ensure_colormap(device, palette_layout, bm.colormap);
                let mrt = plan.single().unwrap_or(false);
                self.ensure_band_epoch_resources(
                    device,
                    bind_groups,
                    bm.active_bands(),
                    bm.epoch.scl.as_ref(),
                    bm.scl_mask_enabled,
                    mrt,
                );
            }
            DrawOverlayContent::TemporalDiff(diff) => {
                self.palettes
                    .ensure_colormap(device, palette_layout, diff.colormap);
                if diff.is_ready() {
                    let n = diff.required_input_bands();
                    let (mrt_a, mrt_b) = plan.pair().unwrap_or((false, false));
                    self.ensure_band_epoch_resources(
                        device,
                        bind_groups,
                        &diff.epoch_a.bands[..n],
                        diff.epoch_a.scl.as_ref(),
                        diff.scl_mask_enabled,
                        mrt_a,
                    );
                    self.ensure_band_epoch_resources(
                        device,
                        bind_groups,
                        &diff.epoch_b.bands[..n],
                        diff.epoch_b.scl.as_ref(),
                        diff.scl_mask_enabled,
                        mrt_b,
                    );
                }
            }
            DrawOverlayContent::TemporalCrossFade(cf) => match &cf.source {
                DrawTemporalCrossFadeSource::BandMathRgb {
                    scl_mask_enabled,
                    epoch_a,
                    epoch_b,
                    ..
                } => {
                    let (mrt_a, mrt_b) = plan.pair().unwrap_or((false, false));
                    if epoch_a.has_bands(3) {
                        self.ensure_band_epoch_resources(
                            device,
                            bind_groups,
                            &epoch_a.bands[..3],
                            epoch_a.scl.as_ref(),
                            *scl_mask_enabled,
                            mrt_a,
                        );
                    }
                    if epoch_b.has_bands(3) {
                        self.ensure_band_epoch_resources(
                            device,
                            bind_groups,
                            &epoch_b.bands[..3],
                            epoch_b.scl.as_ref(),
                            *scl_mask_enabled,
                            mrt_b,
                        );
                    }
                }
                DrawTemporalCrossFadeSource::DirectDisplay { epoch_a, epoch_b } => {
                    self.ensure_patch_set_resources(device, bind_groups, epoch_a.as_ref());
                    self.ensure_patch_set_resources(device, bind_groups, epoch_b.as_ref());
                }
            },
            DrawOverlayContent::DemMosaic(dm) => {
                if dm.relief.mode == crate::terrain::ReliefMode::Slope {
                    self.palettes
                        .ensure_colormap(device, palette_layout, dm.relief.colormap);
                }
                for set in dm.warp_patch_sets() {
                    self.ensure_patch_set_resources(device, bind_groups, set);
                }
            }
        }
    }

    /// Ensure vertex buffers, index buffers, palette LUT bind groups, and
    /// format-appropriate single & MRT texture bind groups exist for every
    /// overlay patch.
    pub(super) fn prepare_resources(
        &mut self,
        device: &wgpu::Device,
        palette_layout: &wgpu::BindGroupLayout,
        bind_groups: &mut TileBindGroupCache,
        snapshot: &DrawSnapshot,
    ) {
        self.palettes.sweep_stale();
        self.layer_mrt_plans.clear();
        self.live_keys.clear();

        if snapshot.overlays.is_empty() {
            self.meshes.relax_to_default();
            return;
        }

        let needed_bytes = self.account_frame_meshes_and_plans(&snapshot.overlays);
        self.meshes.begin_frame(needed_bytes, self.live_keys.iter());

        for (layer_idx, layer) in snapshot.overlays.iter().enumerate() {
            let plan = self.layer_mrt_plans[layer_idx];
            self.ensure_layer_resources(device, palette_layout, bind_groups, layer, plan);
        }

        self.meshes.end_frame(needed_bytes);
    }

    /// Push per-patch and per-composite uniforms for every overlay layer into
    /// the frame-wide `arena`, recording aligned dynamic byte offsets and
    /// projected-AABB scissor rects (intersected with any active swipe
    /// half-plane before scratch passes run).
    pub(super) fn push_uniforms(
        &mut self,
        arena: &mut DynamicUniformArena,
        snapshot: &DrawSnapshot,
        eye: DVec3,
        width: u32,
        height: u32,
        swipe: Option<ResolvedSwipe>,
    ) {
        self.prepared_layers.clear();
        let uniform_ctx = BandMathUniformCtx {
            meshes: &self.meshes,
            snapshot,
            eye,
            width,
            height,
            swipe,
        };
        for (layer_idx, layer) in snapshot.overlays.iter().enumerate() {
            let opacity = clamp_opacity(layer.opacity);
            let plan = self
                .layer_mrt_plans
                .get(layer_idx)
                .copied()
                .unwrap_or_else(|| LayerMrtPlan::for_content(&layer.content));
            let prepared = match &layer.content {
                DrawOverlayContent::Direct { track, warp } => PreparedLayerDraw::Direct {
                    patch_offsets: push_direct_uniforms(
                        &self.meshes,
                        arena,
                        eye,
                        track,
                        warp,
                        opacity,
                    ),
                },
                DrawOverlayContent::BandMath(bm) => {
                    let use_mrt = plan.single().unwrap_or(false);
                    PreparedLayerDraw::BandMath(push_band_math_uniforms(
                        &uniform_ctx,
                        arena,
                        layer.layer_id,
                        bm,
                        use_mrt,
                        opacity,
                    ))
                }
                DrawOverlayContent::TemporalDiff(diff) => {
                    let mrt = plan.pair().unwrap_or((false, false));
                    PreparedLayerDraw::TemporalDiff(push_temporal_diff_uniforms(
                        &uniform_ctx,
                        arena,
                        layer.layer_id,
                        diff,
                        mrt,
                        opacity,
                    ))
                }
                DrawOverlayContent::TemporalCrossFade(cf) => {
                    let mrt = plan.pair().unwrap_or((false, false));
                    PreparedLayerDraw::TemporalCrossFade(push_temporal_cross_fade_uniforms(
                        &uniform_ctx,
                        arena,
                        layer.layer_id,
                        cf,
                        mrt,
                        opacity,
                    ))
                }
                DrawOverlayContent::DemMosaic(dm) => PreparedLayerDraw::DemMosaic(
                    push_dem_mosaic_uniforms(&uniform_ctx, arena, layer.layer_id, dm, opacity),
                ),
            };
            self.prepared_layers.push(prepared);
        }
    }

    /// Record a single direct overlay layer inside an already-open depth-less
    /// color render pass (`@group(0)` camera already bound).
    pub(super) fn record_direct_layer<'a>(
        &'a self,
        pass: &mut wgpu::RenderPass<'a>,
        layer_idx: usize,
        layer: &'a DrawOverlayLayer,
        pipelines: &'a OverlayPipelines,
        arena: &'a DynamicUniformArena,
        bind_groups: &'a TileBindGroupCache,
    ) {
        let DrawOverlayContent::Direct { track, warp } = &layer.content else {
            return;
        };
        let Some(PreparedLayerDraw::Direct { patch_offsets }) = self.prepared_layers.get(layer_idx)
        else {
            return;
        };
        record_direct_layer(
            pass,
            track,
            warp,
            patch_offsets,
            &DirectDrawCtx {
                meshes: &self.meshes,
                palettes: &self.palettes,
                pipelines,
                arena,
                bind_groups,
            },
        );
    }

    /// Record the shared viewport scratch passes for any scratch-backed overlay
    /// layer (`BandMath`, `TemporalDiff`, `TemporalCrossFade`, or `DemMosaic`),
    /// constrained to its clamped projected-AABB scissor rect. Returns `true`
    /// if the layer should proceed to fullscreen composite.
    pub(super) fn record_scratch_layer_passes<'a>(
        &'a self,
        encoder: &mut wgpu::CommandEncoder,
        layer_idx: usize,
        content: &'a DrawOverlayContent,
        ctx: &BandMathPassCtx<'a>,
    ) -> bool {
        match (content, self.prepared_layers.get(layer_idx)) {
            (DrawOverlayContent::BandMath(bm), Some(PreparedLayerDraw::BandMath(prepared))) => {
                record_scratch_passes(&self.meshes, encoder, prepared, bm, ctx)
            }
            (
                DrawOverlayContent::TemporalDiff(diff),
                Some(PreparedLayerDraw::TemporalDiff(prepared)),
            ) => record_temporal_diff_scratch_passes(&self.meshes, encoder, prepared, diff, ctx),
            (
                DrawOverlayContent::TemporalCrossFade(cf),
                Some(PreparedLayerDraw::TemporalCrossFade(prepared)),
            ) => record_temporal_cross_fade_scratch_passes(
                &self.meshes,
                &self.palettes,
                encoder,
                prepared,
                cf,
                ctx,
            ),
            (DrawOverlayContent::DemMosaic(dm), Some(PreparedLayerDraw::DemMosaic(prepared))) => {
                record_dem_mosaic_scratch_passes(
                    &self.meshes,
                    &self.palettes,
                    encoder,
                    prepared,
                    dm,
                    ctx,
                )
            }
            _ => false,
        }
    }

    /// Record the scissored fullscreen composite draw for a scratch-backed
    /// layer (`BandMath`, `TemporalDiff`, `TemporalCrossFade`, or `DemMosaic`)
    /// inside an open depth-less `Rgba8UnormSrgb` color pass, then restore the
    /// full-viewport scissor rect for subsequent draws.
    pub(super) fn record_scratch_layer_composite<'a>(
        &'a self,
        pass: &mut wgpu::RenderPass<'a>,
        layer_idx: usize,
        full_width: u32,
        full_height: u32,
        ctx: &BandMathPassCtx<'a>,
    ) {
        if let Some(spec) = self
            .prepared_layers
            .get(layer_idx)
            .and_then(|p| p.composite_spec([full_width, full_height]))
        {
            record_composite_draw(&self.palettes, pass, spec, ctx);
        }
    }
}
