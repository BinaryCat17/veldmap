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
    DrawOverlayContent, DrawOverlayLayer, DrawOverlayPatch, DrawSnapshot,
    DrawTemporalCrossFadeSource, OverlayMeshKey, OverlayPatchSet, OverlayVertexLayout,
    WarpPatchSetRef,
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

/// Stage per-patch dynamic GPU uniforms into `arena` for every patch matching
/// `expected_layout` (when `Some`) whose warp mesh is currently cached.
fn stage_patch_uniforms<U: bytemuck::Pod>(
    meshes: &OverlayMeshPool,
    arena: &mut DynamicUniformArena,
    eye: DVec3,
    patches: &[DrawOverlayPatch],
    expected_layout: Option<OverlayVertexLayout>,
    mut make_uniform: impl FnMut(usize, &DrawOverlayPatch, [f32; 3]) -> U,
) -> Vec<Option<u32>> {
    let mut offsets = Vec::with_capacity(patches.len());
    for (patch_idx, patch) in patches.iter().enumerate() {
        let layout_ok = expected_layout.is_none_or(|layout| patch.mesh_key.layout == layout);
        let off = layout_ok
            .then(|| meshes.peek(&patch.mesh_key))
            .flatten()
            .map(|mesh| {
                let offset_eye = (mesh.origin_ecef_m - eye).as_vec3().to_array();
                let uniform = make_uniform(patch_idx, patch, offset_eye);
                arena.push(&uniform)
            });
        offsets.push(off);
    }
    offsets
}

/// Typed per-layer MRT decision evaluated once in
/// [`OverlayRenderer::prepare_resources`] and reused in
/// [`OverlayRenderer::push_uniforms`].
#[derive(Clone, Debug, Default)]
enum LayerMrtPlan {
    #[default]
    None,
    Epochs {
        a: Vec<bool>,
        b: Vec<bool>,
    },
}

impl LayerMrtPlan {
    fn for_content(content: &DrawOverlayContent) -> Self {
        match content {
            DrawOverlayContent::Direct { .. } | DrawOverlayContent::DemMosaic(_) => Self::None,
            DrawOverlayContent::BandMath(bm) => {
                let n = bm.formula.required_bands();
                Self::Epochs {
                    a: bm.epochs.iter().map(|e| e.can_use_mrt_for(n)).collect(),
                    b: Vec::new(),
                }
            }
            DrawOverlayContent::TemporalDiff(diff) => {
                if !diff.is_ready() {
                    return Self::None;
                }
                let n = diff.required_input_bands();
                Self::Epochs {
                    a: diff.epoch_a.iter().map(|e| e.can_use_mrt_for(n)).collect(),
                    b: diff.epoch_b.iter().map(|e| e.can_use_mrt_for(n)).collect(),
                }
            }
            DrawOverlayContent::TemporalCrossFade(cf) => match &cf.source {
                DrawTemporalCrossFadeSource::BandMathRgb {
                    epoch_a, epoch_b, ..
                } => Self::Epochs {
                    a: epoch_a
                        .iter()
                        .map(|e| e.has_bands(3) && e.can_use_mrt_for(3))
                        .collect(),
                    b: epoch_b
                        .iter()
                        .map(|e| e.has_bands(3) && e.can_use_mrt_for(3))
                        .collect(),
                },
                DrawTemporalCrossFadeSource::DirectDisplay { .. } => Self::None,
            },
        }
    }

    fn as_slices(&self) -> (&[bool], &[bool]) {
        match self {
            Self::None => (&[], &[]),
            Self::Epochs { a, b } => (a.as_slice(), b.as_slice()),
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

    fn account_frame_meshes_and_plans(&mut self, overlays: &[DrawOverlayLayer]) -> usize {
        self.layer_mrt_plans.reserve(overlays.len());
        let mut needed_bytes = 0usize;
        for layer in overlays {
            let plan = LayerMrtPlan::for_content(&layer.content);
            let (mrt_a, mrt_b) = plan.as_slices();
            layer.content.for_each_patch_set(mrt_a, mrt_b, |ps| {
                OverlayMeshPool::account_patch_set(
                    ps.warp_patch_set(),
                    &mut needed_bytes,
                    &mut self.live_keys,
                );
            });
            self.layer_mrt_plans.push(plan);
        }
        needed_bytes
    }

    fn ensure_layer_resources(
        &mut self,
        device: &wgpu::Device,
        palette_layout: &wgpu::BindGroupLayout,
        bind_groups: &mut TileBindGroupCache,
        layer: &DrawOverlayLayer,
        plan: &LayerMrtPlan,
    ) {
        match &layer.content {
            DrawOverlayContent::Direct { track, .. } => {
                self.palettes.ensure(device, palette_layout, track);
            }
            DrawOverlayContent::BandMath(bm) => {
                self.palettes
                    .ensure_colormap(device, palette_layout, bm.colormap);
            }
            DrawOverlayContent::TemporalDiff(diff) => {
                self.palettes
                    .ensure_colormap(device, palette_layout, diff.colormap);
            }
            DrawOverlayContent::DemMosaic(dm) => {
                if dm.relief.mode == crate::terrain::ReliefMode::Slope {
                    self.palettes
                        .ensure_colormap(device, palette_layout, dm.relief.colormap);
                }
            }
            DrawOverlayContent::TemporalCrossFade(_) => {}
        }

        let (mrt_a, mrt_b) = plan.as_slices();
        layer
            .content
            .for_each_patch_set(mrt_a, mrt_b, |ps| match ps {
                OverlayPatchSet::Single(set) => {
                    self.ensure_patch_set_resources(device, bind_groups, set);
                }
                OverlayPatchSet::Mrt { bands, first } => {
                    for (patch_idx, patch) in first.patches.iter().enumerate() {
                        if let Some(tiles) = mrt_tiles_for_bands(bands, patch_idx) {
                            bind_groups.ensure_mrt(device, tiles);
                        }
                        self.meshes.ensure_patch_mesh(device, first, patch);
                    }
                }
            });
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
            let plan = std::mem::take(&mut self.layer_mrt_plans[layer_idx]);
            self.ensure_layer_resources(device, palette_layout, bind_groups, layer, &plan);
            self.layer_mrt_plans[layer_idx] = plan;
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
            let computed_plan;
            let plan = match self.layer_mrt_plans.get(layer_idx) {
                Some(p) => p,
                None => {
                    computed_plan = LayerMrtPlan::for_content(&layer.content);
                    &computed_plan
                }
            };
            let (mrt_a, mrt_b) = plan.as_slices();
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
                    PreparedLayerDraw::BandMath(push_band_math_uniforms(
                        &uniform_ctx,
                        arena,
                        layer.layer_id,
                        bm,
                        mrt_a,
                        opacity,
                    ))
                }
                DrawOverlayContent::TemporalDiff(diff) => {
                    PreparedLayerDraw::TemporalDiff(push_temporal_diff_uniforms(
                        &uniform_ctx,
                        arena,
                        layer.layer_id,
                        diff,
                        (mrt_a, mrt_b),
                        opacity,
                    ))
                }
                DrawOverlayContent::TemporalCrossFade(cf) => {
                    PreparedLayerDraw::TemporalCrossFade(push_temporal_cross_fade_uniforms(
                        &uniform_ctx,
                        arena,
                        layer.layer_id,
                        cf,
                        (mrt_a, mrt_b),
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
