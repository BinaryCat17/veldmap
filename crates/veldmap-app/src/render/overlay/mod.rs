//! Depth-less post-body warp-mesh overlay renderer supporting direct `Display`
//! (`Rgba8UnormSrgb`), `Scientific` (`R32Float`/`R16Uint` 8-tap nodata-trilinear + live
//! linear/dB stretch + colormap), `Categorical` (`R8Uint`/`R16Uint`),
//! analytical `Relief` (`R32Float` 56 B contravariant-tangent Hillshade /
//! Slope / Aspect / Elevation), multi-geocell `DemMosaic` (`Rgba8UnormSrgb` `blend: None`
//! scratch + single fullscreen Multiply/Alpha composite), multi-asset
//! screen-space `BandMath` (`1..=4` `R32Float` scratch passes with MRT fast
//! path + optional `R8Uint` `QA` mask + fullscreen composite), and dual-epoch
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
    PreparedBandMath, ScratchCompositeDrawSpec, push_band_math_uniforms, record_composite_draw,
    record_scratch_passes,
};
use dem_mosaic::{
    PreparedDemMosaic, PreparedDisplayMosaic, push_dem_mosaic_uniforms,
    push_display_mosaic_uniforms, record_dem_mosaic_scratch_passes,
    record_display_mosaic_scratch_passes,
};
use direct::{DirectDrawCtx, push_direct_uniforms, record_direct_layer};
use mesh::OverlayMeshPool;
pub(super) use mesh::{OverlayVertex, ReliefVertex};
use scratch_epoch::{BandMathUniformCtx, mrt_tiles_for_bands};
pub(super) use scratch_epoch::{ScratchPassCtx, begin_color_only_pass};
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
            DrawOverlayContent::Direct { .. }
            | DrawOverlayContent::DisplayMosaic(_)
            | DrawOverlayContent::DemMosaic(_) => Self::None,
            DrawOverlayContent::BandMath(bm) => {
                let n = bm.mode.required_bands();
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
                DrawTemporalCrossFadeSource::BandMathScalar {
                    expr,
                    epoch_a,
                    epoch_b,
                    ..
                } => {
                    let n = expr.required_bands();
                    Self::Epochs {
                        a: epoch_a
                            .iter()
                            .map(|e| e.has_bands(n) && e.can_use_mrt_for(n))
                            .collect(),
                        b: epoch_b
                            .iter()
                            .map(|e| e.has_bands(n) && e.can_use_mrt_for(n))
                            .collect(),
                    }
                }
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
            DrawOverlayContent::TemporalEpochSwipe(es) => {
                let half_mrt = |half: &DrawOverlayContent| match half {
                    DrawOverlayContent::BandMath(bm) => {
                        let n = bm.mode.required_bands();
                        bm.epochs.iter().map(|e| e.can_use_mrt_for(n)).collect()
                    }
                    _ => Vec::new(),
                };
                Self::Epochs {
                    a: half_mrt(&es.epoch_a),
                    b: half_mrt(&es.epoch_b),
                }
            }
        }
    }

    fn as_slices(&self) -> (&[bool], &[bool]) {
        match self {
            Self::None => (&[], &[]),
            Self::Epochs { a, b } => (a.as_slice(), b.as_slice()),
        }
    }
}

/// Prepared state for one half (`Epoch A` or `Epoch B`) of an intra-layer
/// [`DrawOverlayContent::TemporalEpochSwipe`] layer.
struct PreparedSwipeHalf {
    clip_scissor: Option<[u32; 4]>,
    draw: Option<Box<PreparedLayerDraw>>,
}

/// Prepared per-layer GPU uniform offsets & scissor bounds built once in
/// [`OverlayRenderer::push_uniforms`] and consumed during segmented Pass-2
/// recording.
enum PreparedLayerDraw {
    Direct {
        patch_offsets: Vec<Option<u32>>,
    },
    DisplayMosaic(PreparedDisplayMosaic),
    BandMath(PreparedBandMath),
    TemporalDiff(PreparedTemporalDiff),
    TemporalCrossFade(PreparedTemporalCrossFade),
    TemporalEpochSwipe {
        half_a: PreparedSwipeHalf,
        half_b: PreparedSwipeHalf,
    },
    DemMosaic(PreparedDemMosaic),
}

impl PreparedLayerDraw {
    fn composite_spec(&self, viewport: [u32; 2]) -> Option<ScratchCompositeDrawSpec> {
        match self {
            Self::Direct { .. } | Self::TemporalEpochSwipe { .. } => None,
            Self::DisplayMosaic(p) => Some(ScratchCompositeDrawSpec::Present {
                scissor: p.scissor?,
                present_offset: p.composite_offset?,
                multiply_blend: false,
                viewport,
            }),
            Self::BandMath(p) => {
                let scissor = p.scissor?;
                let offset = p.final_offset?;
                if p.use_rgba_present {
                    Some(ScratchCompositeDrawSpec::Present {
                        scissor,
                        present_offset: offset,
                        multiply_blend: false,
                        viewport,
                    })
                } else {
                    Some(ScratchCompositeDrawSpec::BandMath {
                        scissor,
                        composite_offset: offset,
                        colormap: p.colormap,
                        viewport,
                    })
                }
            }
            Self::TemporalDiff(p) => {
                let scissor = p.scissor?;
                let offset = p.final_offset?;
                if p.use_rgba_present {
                    Some(ScratchCompositeDrawSpec::Present {
                        scissor,
                        present_offset: offset,
                        multiply_blend: false,
                        viewport,
                    })
                } else {
                    Some(ScratchCompositeDrawSpec::BandMath {
                        scissor,
                        composite_offset: offset,
                        colormap: p.colormap,
                        viewport,
                    })
                }
            }
            Self::TemporalCrossFade(p) => Some(ScratchCompositeDrawSpec::Present {
                scissor: p.scissor?,
                present_offset: p.present_offset?,
                multiply_blend: false,
                viewport,
            }),
            Self::DemMosaic(p) => Some(ScratchCompositeDrawSpec::Present {
                scissor: p.scissor?,
                present_offset: p.composite_offset?,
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

    fn ensure_content_palettes(
        &mut self,
        device: &wgpu::Device,
        palette_layout: &wgpu::BindGroupLayout,
        content: &DrawOverlayContent,
    ) {
        match content {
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
                if matches!(
                    dm.relief.mode,
                    crate::terrain::ReliefMode::Slope | crate::terrain::ReliefMode::Elevation
                ) {
                    self.palettes
                        .ensure_colormap(device, palette_layout, dm.relief.colormap);
                }
            }
            DrawOverlayContent::TemporalEpochSwipe(es) => {
                self.ensure_content_palettes(device, palette_layout, &es.epoch_a);
                self.ensure_content_palettes(device, palette_layout, &es.epoch_b);
            }
            DrawOverlayContent::TemporalCrossFade(cf) => {
                if let DrawTemporalCrossFadeSource::BandMathScalar { colormap, .. } = &cf.source {
                    self.palettes
                        .ensure_colormap(device, palette_layout, *colormap);
                }
            }
            DrawOverlayContent::DisplayMosaic(_) => {}
        }
    }

    fn ensure_layer_resources(
        &mut self,
        device: &wgpu::Device,
        palette_layout: &wgpu::BindGroupLayout,
        bind_groups: &mut TileBindGroupCache,
        layer: &DrawOverlayLayer,
        plan: &LayerMrtPlan,
    ) {
        self.ensure_content_palettes(device, palette_layout, &layer.content);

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
                DrawOverlayContent::TemporalEpochSwipe(es) => {
                    let (clip_a, clip_b) = match swipe
                        .and_then(|sw| sw.intra_layer_epoch_scissors(layer.layer_id, width, height))
                    {
                        Some(pair) => pair,
                        None => {
                            let full_or_layer = match swipe {
                                Some(sw) => sw.scissor_for_layer(layer.layer_id, width, height),
                                None => (width > 0 && height > 0).then_some([0, 0, width, height]),
                            };
                            (None, full_or_layer)
                        }
                    };
                    let half_a = push_swipe_half_uniforms(
                        &uniform_ctx,
                        arena,
                        layer.layer_id,
                        clip_a,
                        &es.epoch_a,
                        mrt_a,
                        opacity,
                    );
                    let half_b = push_swipe_half_uniforms(
                        &uniform_ctx,
                        arena,
                        layer.layer_id,
                        clip_b,
                        &es.epoch_b,
                        mrt_b,
                        opacity,
                    );
                    PreparedLayerDraw::TemporalEpochSwipe { half_a, half_b }
                }
                single => push_single_epoch_uniforms(
                    &uniform_ctx,
                    arena,
                    layer.layer_id,
                    None,
                    single,
                    mrt_a,
                    opacity,
                )
                .unwrap_or_else(|| PreparedLayerDraw::Direct {
                    patch_offsets: Vec::new(),
                }),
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
        ctx: &ScratchPassCtx<'a>,
    ) -> bool {
        let Some(prepared) = self.prepared_layers.get(layer_idx) else {
            return false;
        };
        record_prepared_scratch_passes(
            &self.meshes,
            &self.palettes,
            encoder,
            content,
            prepared,
            ctx,
        )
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
        ctx: &ScratchPassCtx<'a>,
    ) {
        if let Some(spec) = self
            .prepared_layers
            .get(layer_idx)
            .and_then(|p| p.composite_spec([full_width, full_height]))
        {
            record_composite_draw(&self.palettes, pass, spec, ctx);
        }
    }

    fn prepared_swipe_half(&self, layer_idx: usize, half_idx: usize) -> Option<&PreparedSwipeHalf> {
        let PreparedLayerDraw::TemporalEpochSwipe { half_a, half_b } =
            self.prepared_layers.get(layer_idx)?
        else {
            return None;
        };
        Some(if half_idx == 0 { half_a } else { half_b })
    }

    /// Return whether half `half_idx` (`0` = Epoch A, `1` = Epoch B) of an
    /// intra-layer `TemporalEpochSwipe` has a non-empty scissor and prepared
    /// draw state.
    pub(super) fn swipe_half_has_work(&self, layer_idx: usize, half_idx: usize) -> bool {
        self.prepared_swipe_half(layer_idx, half_idx)
            .is_some_and(|h| h.clip_scissor.is_some() && h.draw.is_some())
    }

    /// Record scratch passes for one half (`0` = Epoch A, `1` = Epoch B) of an
    /// intra-layer `TemporalEpochSwipe` layer, reusing the shared scratch pool.
    pub(super) fn record_swipe_half_scratch<'a>(
        &'a self,
        encoder: &mut wgpu::CommandEncoder,
        layer_idx: usize,
        half_idx: usize,
        content: &'a DrawOverlayContent,
        ctx: &ScratchPassCtx<'a>,
    ) -> bool {
        let Some(draw) = self
            .prepared_swipe_half(layer_idx, half_idx)
            .and_then(|h| h.draw.as_deref())
        else {
            return false;
        };
        record_prepared_scratch_passes(&self.meshes, &self.palettes, encoder, content, draw, ctx)
    }

    /// Record the color-pass draw (either scissored direct warp meshes or
    /// fullscreen scratch composite) for one half (`0` = Epoch A, `1` = Epoch B)
    /// of an intra-layer `TemporalEpochSwipe` layer inside an open
    /// `LoadOp::Load` pass, restoring the full-viewport scissor afterward.
    #[expect(
        clippy::too_many_arguments,
        reason = "reuses existing pass-level renderer borrows without wrapping in a transient struct"
    )]
    pub(super) fn record_swipe_half_color<'a>(
        &'a self,
        pass: &mut wgpu::RenderPass<'a>,
        layer_idx: usize,
        half_idx: usize,
        content: &'a DrawOverlayContent,
        target_dims: [u32; 2],
        pipelines: &'a OverlayPipelines,
        bm_ctx: Option<&ScratchPassCtx<'a>>,
        arena: &'a DynamicUniformArena,
        bind_groups: &'a TileBindGroupCache,
    ) {
        let Some(half) = self.prepared_swipe_half(layer_idx, half_idx) else {
            return;
        };
        let (Some(clip), Some(draw)) = (half.clip_scissor, half.draw.as_deref()) else {
            return;
        };
        match (content, draw) {
            (
                DrawOverlayContent::Direct { track, warp },
                PreparedLayerDraw::Direct { patch_offsets },
            ) => {
                pass.set_scissor_rect(clip[0], clip[1], clip[2], clip[3]);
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
                pass.set_scissor_rect(0, 0, target_dims[0], target_dims[1]);
            }
            (_, prepared) => {
                if let (Some(spec), Some(ctx)) = (prepared.composite_spec(target_dims), bm_ctx) {
                    record_composite_draw(&self.palettes, pass, spec, ctx);
                }
            }
        }
    }
}

fn push_single_epoch_uniforms(
    ctx: &BandMathUniformCtx<'_>,
    arena: &mut DynamicUniformArena,
    layer_id: u64,
    clip_override: Option<[u32; 4]>,
    content: &DrawOverlayContent,
    mrt_flags: &[bool],
    opacity: f32,
) -> Option<PreparedLayerDraw> {
    match content {
        DrawOverlayContent::Direct { track, warp } => Some(PreparedLayerDraw::Direct {
            patch_offsets: push_direct_uniforms(ctx.meshes, arena, ctx.eye, track, warp, opacity),
        }),
        DrawOverlayContent::DisplayMosaic(dm) => Some(PreparedLayerDraw::DisplayMosaic(
            push_display_mosaic_uniforms(ctx, arena, layer_id, clip_override, dm, opacity),
        )),
        DrawOverlayContent::BandMath(bm) => Some(PreparedLayerDraw::BandMath(
            push_band_math_uniforms(ctx, arena, layer_id, clip_override, bm, mrt_flags, opacity),
        )),
        DrawOverlayContent::DemMosaic(dm) => Some(PreparedLayerDraw::DemMosaic(
            push_dem_mosaic_uniforms(ctx, arena, layer_id, clip_override, dm, opacity),
        )),
        // Nested temporal layers are not single-epoch overlays.
        DrawOverlayContent::TemporalDiff(_)
        | DrawOverlayContent::TemporalCrossFade(_)
        | DrawOverlayContent::TemporalEpochSwipe(_) => None,
    }
}

fn push_swipe_half_uniforms(
    ctx: &BandMathUniformCtx<'_>,
    arena: &mut DynamicUniformArena,
    layer_id: u64,
    clip_scissor: Option<[u32; 4]>,
    content: &DrawOverlayContent,
    mrt_flags: &[bool],
    opacity: f32,
) -> PreparedSwipeHalf {
    let Some(clip) = clip_scissor else {
        return PreparedSwipeHalf {
            clip_scissor: None,
            draw: None,
        };
    };
    let draw = if matches!(content, DrawOverlayContent::Direct { warp, .. } if warp.is_empty()) {
        None
    } else {
        push_single_epoch_uniforms(
            ctx,
            arena,
            layer_id,
            Some(clip),
            content,
            mrt_flags,
            opacity,
        )
        .map(Box::new)
    };
    PreparedSwipeHalf {
        clip_scissor: Some(clip),
        draw,
    }
}

fn record_prepared_scratch_passes<'a>(
    meshes: &'a OverlayMeshPool,
    palettes: &'a PaletteCache,
    encoder: &mut wgpu::CommandEncoder,
    content: &'a DrawOverlayContent,
    prepared: &PreparedLayerDraw,
    ctx: &ScratchPassCtx<'a>,
) -> bool {
    match (content, prepared) {
        (DrawOverlayContent::DisplayMosaic(dm), PreparedLayerDraw::DisplayMosaic(prepared)) => {
            record_display_mosaic_scratch_passes(meshes, encoder, prepared, dm, ctx)
        }
        (DrawOverlayContent::BandMath(bm), PreparedLayerDraw::BandMath(prepared)) => {
            record_scratch_passes(meshes, palettes, encoder, prepared, bm, ctx)
        }
        (DrawOverlayContent::TemporalDiff(diff), PreparedLayerDraw::TemporalDiff(prepared)) => {
            record_temporal_diff_scratch_passes(meshes, palettes, encoder, prepared, diff, ctx)
        }
        (
            DrawOverlayContent::TemporalCrossFade(cf),
            PreparedLayerDraw::TemporalCrossFade(prepared),
        ) => {
            record_temporal_cross_fade_scratch_passes(meshes, palettes, encoder, prepared, cf, ctx)
        }
        (DrawOverlayContent::DemMosaic(dm), PreparedLayerDraw::DemMosaic(prepared)) => {
            record_dem_mosaic_scratch_passes(meshes, palettes, encoder, prepared, dm, ctx)
        }
        _ => false,
    }
}
