//! Shared per-epoch `R32Float` + optional tri-state `R8Uint` QA mask scratch
//! uniform preparation and render-pass recording reused by single-epoch
//! `BandMath` and dual-epoch temporal (`TemporalDiff`, `TemporalCrossFade`)
//! layers.

use std::sync::Arc;

use veldmap_core::glam::DVec3;
use veldmap_core::tile::PixelFormat;

use crate::gpu_tiles::GpuTile;

use super::super::bind_groups::TileBindGroupCache;
use super::super::pipelines::ScratchPipelines;
use super::super::scissor::{
    compute_patch_sets_scissor_rect, resolve_overlay_scissor, resolve_overlay_scissor_with_clip,
};
use super::super::scratch::{QUIET_NAN_BITS, ScratchTargetPool};
use super::super::snapshot::{
    DrawOverlayPatch, DrawQaMaskConfig, DrawScratchBand, DrawScratchMask, DrawSnapshot,
    OverlayVertexLayout, WarpPatchSetRef,
};
use super::super::swipe::{ResolvedSwipe, intersect_scissor_rects};
use super::super::uniforms::{
    DynamicUniformArena, ScratchBandPatchUniform, ScratchMaskPatchUniform, ScratchMrtPatchUniform,
    UniformSlot,
};
use super::mesh::OverlayMeshPool;
use super::{sanitize_scale_offset, stage_patch_uniforms};

/// Borrowed GPU resources shared across `BandMath`, mosaic, and dual-epoch
/// temporal scratch and composite/present pass recording.
pub(in crate::render) struct ScratchPassCtx<'a> {
    pub(in crate::render) camera_bg: &'a wgpu::BindGroup,
    pub(in crate::render) pipelines: &'a ScratchPipelines,
    pub(in crate::render) scratch: &'a ScratchTargetPool,
    pub(in crate::render) arena: &'a DynamicUniformArena,
    pub(in crate::render) bind_groups: &'a TileBindGroupCache,
}

/// Frame-level inputs shared across all BandMath / mosaic / temporal uniform pushes in a frame.
pub(super) struct BandMathUniformCtx<'a> {
    pub(super) meshes: &'a OverlayMeshPool,
    pub(super) snapshot: &'a DrawSnapshot,
    pub(super) eye: DVec3,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) swipe: Option<ResolvedSwipe>,
}

impl BandMathUniformCtx<'_> {
    pub(super) fn resolve_scissor<'a>(
        &self,
        layer_id: u64,
        opacity: f32,
        ready: bool,
        patch_sets: impl IntoIterator<Item = WarpPatchSetRef<'a>>,
    ) -> Option<[u32; 4]> {
        resolve_overlay_scissor(
            &self.snapshot.camera,
            self.width,
            self.height,
            self.swipe,
            layer_id,
            opacity,
            ready,
            patch_sets,
        )
    }

    pub(super) fn resolve_scissor_or_clip<'a>(
        &self,
        layer_id: u64,
        clip_override: Option<[u32; 4]>,
        opacity: f32,
        ready: bool,
        patch_sets: impl IntoIterator<Item = WarpPatchSetRef<'a>>,
    ) -> Option<[u32; 4]> {
        match clip_override {
            Some(clip) => resolve_overlay_scissor_with_clip(
                &self.snapshot.camera,
                self.width,
                self.height,
                Some(clip),
                opacity,
                ready,
                patch_sets,
            ),
            None => self.resolve_scissor(layer_id, opacity, ready, patch_sets),
        }
    }

    /// Compute the per-scene projected AABB scissor intersected with the
    /// enclosing layer scissor, returning `None` if this scene lies wholly
    /// outside `layer_scissor`.
    pub(super) fn resolve_scene_scissor<'a>(
        &self,
        layer_scissor: [u32; 4],
        patch_sets: impl IntoIterator<Item = WarpPatchSetRef<'a>>,
    ) -> Option<[u32; 4]> {
        let projected = compute_patch_sets_scissor_rect(
            &self.snapshot.camera,
            self.width,
            self.height,
            patch_sets,
        )?;
        intersect_scissor_rects(projected, layer_scissor)
    }
}

/// Prepared dynamic uniform offsets for one float-band + optional QA mask epoch.
pub(super) struct PreparedBandEpoch {
    pub(super) mrt_patch_offsets: Option<Vec<Option<u32>>>,
    /// Per-band, per-piece, per-patch dynamic uniform offsets (`[band][piece][patch]`).
    pub(super) per_band_offsets: Vec<Vec<Vec<Option<u32>>>>,
    pub(super) mask_offsets: Vec<Option<u32>>,
    pub(super) has_active_mask: bool,
}

pub(super) fn mrt_tiles_for_bands(
    bands: &[DrawScratchBand],
    patch_idx: usize,
) -> Option<[&Arc<GpuTile>; 4]> {
    let first = &bands
        .first()?
        .single_piece()?
        .warp
        .patches
        .get(patch_idx)?
        .texture;
    let t0 = first;
    let t1 = bands
        .get(1)
        .and_then(DrawScratchBand::single_piece)
        .and_then(|p| p.warp.patches.get(patch_idx))
        .map_or(first, |p| &p.texture);
    let t2 = bands
        .get(2)
        .and_then(DrawScratchBand::single_piece)
        .and_then(|p| p.warp.patches.get(patch_idx))
        .map_or(first, |p| &p.texture);
    let t3 = bands
        .get(3)
        .and_then(DrawScratchBand::single_piece)
        .and_then(|p| p.warp.patches.get(patch_idx))
        .map_or(first, |p| &p.texture);
    Some([t0, t1, t2, t3])
}

#[inline]
pub(super) fn encode_nodata_u32(nodata_u16: Option<u16>) -> u32 {
    nodata_u16.map_or(u32::MAX, u32::from)
}

fn push_mrt_uniforms(
    meshes: &OverlayMeshPool,
    arena: &mut DynamicUniformArena,
    eye: DVec3,
    bands: &[DrawScratchBand],
) -> Vec<Option<u32>> {
    let Some(first_piece) = bands.first().and_then(DrawScratchBand::single_piece) else {
        return Vec::new();
    };
    stage_patch_uniforms(
        meshes,
        arena,
        eye,
        &first_piece.warp.patches,
        Some(OverlayVertexLayout::Standard),
        |patch_idx, _, offset_eye| {
            let mut uv_rects = [[0.0f32; 4]; 4];
            let mut scale_offsets = [[1.0f32, 0.0, 0.0, 0.0]; 4];
            let mut mip_counts = [1u32; 4];
            let mut nodata_values = [u32::MAX; 4];
            for (b_idx, band) in bands.iter().take(4).enumerate() {
                if let Some(piece) = band.single_piece()
                    && let Some(bp) = piece.warp.patches.get(patch_idx)
                {
                    uv_rects[b_idx] = bp.uv_rect;
                    let (sc, of) = sanitize_scale_offset(piece.scale, piece.offset);
                    scale_offsets[b_idx] = [sc, of, 0.0, 0.0];
                    mip_counts[b_idx] = bp.texture.mip_level_count.max(1);
                    nodata_values[b_idx] = encode_nodata_u32(piece.nodata_u16);
                }
            }
            ScratchMrtPatchUniform {
                offset_eye,
                nan_bits: QUIET_NAN_BITS,
                uv_rects,
                scale_offsets,
                mip_counts,
                nodata_values,
            }
        },
    )
}

fn push_band_piece_uniforms(
    meshes: &OverlayMeshPool,
    arena: &mut DynamicUniformArena,
    eye: DVec3,
    patches: &[DrawOverlayPatch],
    scale: f32,
    offset: f32,
    nodata_u16: Option<u16>,
) -> Vec<Option<u32>> {
    let (sc, of) = sanitize_scale_offset(scale, offset);
    let nodata_u32 = encode_nodata_u32(nodata_u16);
    stage_patch_uniforms(
        meshes,
        arena,
        eye,
        patches,
        Some(OverlayVertexLayout::Standard),
        |_, patch, offset_eye| ScratchBandPatchUniform {
            offset_eye,
            scale: sc,
            uv_rect: patch.uv_rect,
            offset: of,
            mip_count: patch.texture.mip_level_count.max(1),
            nodata_u32,
            _pad1: 0,
        },
    )
}

fn push_per_band_uniforms(
    meshes: &OverlayMeshPool,
    arena: &mut DynamicUniformArena,
    eye: DVec3,
    bands: &[DrawScratchBand],
) -> Vec<Vec<Vec<Option<u32>>>> {
    bands
        .iter()
        .map(|band| {
            band.pieces
                .iter()
                .map(|piece| {
                    push_band_piece_uniforms(
                        meshes,
                        arena,
                        eye,
                        &piece.warp.patches,
                        piece.scale,
                        piece.offset,
                        piece.nodata_u16,
                    )
                })
                .collect()
        })
        .collect()
}

fn push_mask_uniforms(
    meshes: &OverlayMeshPool,
    arena: &mut DynamicUniformArena,
    eye: DVec3,
    qa: Option<&DrawScratchMask>,
    qa_mask: DrawQaMaskConfig,
) -> (Vec<Option<u32>>, bool) {
    let has_active_mask = qa.is_some_and(|m| qa_mask.enabled && !m.warp.is_empty());
    let mask_offsets = if has_active_mask && let Some(qa) = qa {
        let has_nodata = u32::from(qa.nodata_value.is_some());
        let nodata_value = qa.nodata_value.unwrap_or(0);
        let native_dilate_radius = u32::from(qa_mask.dilate_radius_px.min(2));
        stage_patch_uniforms(
            meshes,
            arena,
            eye,
            &qa.warp.patches,
            Some(OverlayVertexLayout::Standard),
            |_, patch, offset_eye| {
                // Only dilate at native QA resolution (`carrier_level == 0`) so
                // coarse overviews (`carrier_level > 0`) never explode into
                // 480–960 m holes.
                let dilate_radius_px = if patch.carrier_level == 0 {
                    native_dilate_radius
                } else {
                    0
                };
                ScratchMaskPatchUniform {
                    offset_eye,
                    qa_mode: qa_mask.gpu_mode,
                    uv_rect: patch.uv_rect,
                    qa_mask_bits: qa_mask.mask_bits,
                    has_nodata,
                    nodata_value,
                    dilate_radius_px,
                    dilate_mask_bits: qa_mask.dilate_mask_bits,
                    gutter: u32::from(patch.texture.gutter),
                    valid_w: patch.texture.valid_w,
                    valid_h: patch.texture.valid_h,
                }
            },
        )
    } else {
        Vec::new()
    };
    (mask_offsets, has_active_mask)
}

pub(super) fn push_band_epoch_uniforms(
    meshes: &OverlayMeshPool,
    arena: &mut DynamicUniformArena,
    eye: DVec3,
    bands: &[DrawScratchBand],
    qa: Option<&DrawScratchMask>,
    qa_mask: DrawQaMaskConfig,
    use_mrt: bool,
) -> PreparedBandEpoch {
    let (mrt_patch_offsets, per_band_offsets) =
        if use_mrt && bands.len() >= 2 && bands.iter().all(|b| b.single_piece().is_some()) {
            (
                Some(push_mrt_uniforms(meshes, arena, eye, bands)),
                Vec::new(),
            )
        } else {
            (None, push_per_band_uniforms(meshes, arena, eye, bands))
        };
    let (mask_offsets, has_active_mask) = push_mask_uniforms(meshes, arena, eye, qa, qa_mask);
    PreparedBandEpoch {
        mrt_patch_offsets,
        per_band_offsets,
        mask_offsets,
        has_active_mask,
    }
}

pub(super) fn color_clear_attachment(
    view: &wgpu::TextureView,
    clear_color: wgpu::Color,
) -> Option<wgpu::RenderPassColorAttachment<'_>> {
    Some(wgpu::RenderPassColorAttachment {
        view,
        depth_slice: None,
        resolve_target: None,
        ops: wgpu::Operations {
            load: wgpu::LoadOp::Clear(clear_color),
            store: wgpu::StoreOp::Store,
        },
    })
}

pub(super) fn color_load_attachment(
    view: &wgpu::TextureView,
) -> Option<wgpu::RenderPassColorAttachment<'_>> {
    Some(wgpu::RenderPassColorAttachment {
        view,
        depth_slice: None,
        resolve_target: None,
        ops: wgpu::Operations {
            load: wgpu::LoadOp::Load,
            store: wgpu::StoreOp::Store,
        },
    })
}

fn float_clear_attachments(
    views: &[wgpu::TextureView],
    count: usize,
) -> ([Option<wgpu::RenderPassColorAttachment<'_>>; 4], usize) {
    let n = count.min(views.len()).min(4);
    let attachments = std::array::from_fn(|idx| {
        if idx < n {
            color_clear_attachment(&views[idx], wgpu::Color::TRANSPARENT)
        } else {
            None
        }
    });
    (attachments, n)
}

pub(in crate::render) fn begin_color_only_pass<'a>(
    encoder: &'a mut wgpu::CommandEncoder,
    label: &'static str,
    color_attachments: &[Option<wgpu::RenderPassColorAttachment<'a>>],
) -> wgpu::RenderPass<'a> {
    encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some(label),
        color_attachments,
        depth_stencil_attachment: None,
        timestamp_writes: None,
        occlusion_query_set: None,
        multiview_mask: None,
    })
}

pub(super) fn record_scratch_single_patches<'a>(
    meshes: &'a OverlayMeshPool,
    pass: &mut wgpu::RenderPass<'a>,
    patches: &'a [DrawOverlayPatch],
    offsets: &[Option<u32>],
    arena: &'a DynamicUniformArena,
    uniform_slot: UniformSlot,
    mut resolve_tex_bg: impl FnMut(&'a Arc<GpuTile>) -> Option<&'a wgpu::BindGroup>,
) {
    let uniform_bg = arena.bind_group(uniform_slot);
    let mut last_idx_key: Option<(u32, bool)> = None;
    let mut last_tex_id: Option<u64> = None;
    for (patch, &dyn_offset) in patches.iter().zip(offsets.iter()) {
        let Some(dyn_offset) = dyn_offset else {
            continue;
        };
        let Some(mesh) = meshes.peek(&patch.mesh_key) else {
            continue;
        };
        let Some(tex_bg) = resolve_tex_bg(&patch.texture) else {
            continue;
        };
        if last_tex_id != Some(patch.texture.tile_id) {
            pass.set_bind_group(2, tex_bg, &[]);
            last_tex_id = Some(patch.texture.tile_id);
        }
        meshes.draw_indexed_patch(pass, mesh, &mut last_idx_key, uniform_bg, dyn_offset);
    }
}

/// Rasterize `band_count` `R32Float` bands (quiet-NaN initialized via merged
/// `LoadOp::Clear(TRANSPARENT)` + scissored NaN fill) into `float_views[0..band_count]`
/// plus optional tri-state `R8Uint` QA mask (`0u` clear/uncovered, `1u` swath
/// nodata, `2u` in-footprint masked) into `mask_view`.
pub(super) fn record_band_epoch_scratch<'a>(
    meshes: &'a OverlayMeshPool,
    encoder: &mut wgpu::CommandEncoder,
    scissor: [u32; 4],
    bands: &'a [DrawScratchBand],
    qa: Option<&'a DrawScratchMask>,
    prepared: &PreparedBandEpoch,
    ctx: &ScratchPassCtx<'a>,
) -> bool {
    let [sx, sy, sw, sh] = scissor;
    let band_count = bands.len().min(4);
    let float_views = ctx.scratch.float_views();
    if band_count == 0 || float_views.len() < band_count {
        return false;
    }

    if let Some(mrt_offsets) = &prepared.mrt_patch_offsets
        && let Some(first_piece) = bands[0].single_piece()
        && let Some(mrt_format) = first_piece.warp.patches.first().map(|p| p.texture.format)
    {
        let (attachments, n) = float_clear_attachments(float_views, band_count);
        let mut pass = begin_color_only_pass(
            encoder,
            "band-math scratch NaN fill + MRT",
            &attachments[..n],
        );
        pass.set_scissor_rect(sx, sy, sw, sh);
        pass.set_pipeline(ctx.pipelines.clear_for_count(n));
        pass.set_bind_group(0, ctx.scratch.nan_clear_bind_group(), &[]);
        pass.draw(0..3, 0..1);

        pass.set_pipeline(ctx.pipelines.mrt_for_format(mrt_format, n));
        pass.set_bind_group(0, ctx.camera_bg, &[]);
        let uniform_bg = ctx.arena.bind_group(UniformSlot::ScratchMrt);
        let first = &first_piece.warp;
        let mut last_idx_key: Option<(u32, bool)> = None;
        let mut last_mrt_ids: Option<[u64; 4]> = None;
        for (patch_idx, (patch, &dyn_offset)) in
            first.patches.iter().zip(mrt_offsets.iter()).enumerate()
        {
            let Some(dyn_offset) = dyn_offset else {
                continue;
            };
            let Some(mesh) = meshes.peek(&patch.mesh_key) else {
                continue;
            };
            let Some(tiles) = mrt_tiles_for_bands(bands, patch_idx) else {
                continue;
            };
            let Some(mrt_bg) = ctx.bind_groups.get_mrt(tiles, mrt_format) else {
                continue;
            };
            let mrt_ids = tiles.map(|t| t.tile_id);
            if last_mrt_ids != Some(mrt_ids) {
                pass.set_bind_group(2, mrt_bg, &[]);
                last_mrt_ids = Some(mrt_ids);
            }
            meshes.draw_indexed_patch(&mut pass, mesh, &mut last_idx_key, uniform_bg, dyn_offset);
        }
    } else {
        let uniform_bg = ctx.arena.bind_group(UniformSlot::ScratchBand);
        for ((band, piece_offsets), view) in bands
            .iter()
            .zip(prepared.per_band_offsets.iter())
            .zip(float_views[..band_count].iter())
        {
            let attachments = [color_clear_attachment(view, wgpu::Color::TRANSPARENT)];
            let mut pass = begin_color_only_pass(
                encoder,
                "band-math single-band NaN fill + scratch pass",
                &attachments,
            );
            pass.set_scissor_rect(sx, sy, sw, sh);
            pass.set_pipeline(ctx.pipelines.clear_for_count(1));
            pass.set_bind_group(0, ctx.scratch.nan_clear_bind_group(), &[]);
            pass.draw(0..3, 0..1);

            if !band.pieces.is_empty() {
                let mut active_fmt: Option<PixelFormat> = None;
                let mut last_idx_key: Option<(u32, bool)> = None;
                let mut last_tex_id: Option<u64> = None;
                for (piece, offsets) in band.pieces.iter().zip(piece_offsets.iter()) {
                    if piece.warp.is_empty() {
                        continue;
                    }
                    for (patch, &dyn_offset) in piece.warp.patches.iter().zip(offsets.iter()) {
                        let Some(dyn_offset) = dyn_offset else {
                            continue;
                        };
                        let Some(mesh) = meshes.peek(&patch.mesh_key) else {
                            continue;
                        };
                        let fmt = patch.texture.format;
                        let (pipeline, tex_bg) = match fmt {
                            PixelFormat::R32Float => (
                                &ctx.pipelines.band_single,
                                ctx.bind_groups.get(&patch.texture, PixelFormat::R32Float),
                            ),
                            PixelFormat::R16Uint => (
                                &ctx.pipelines.band_single_u16,
                                ctx.bind_groups.get_uint(&patch.texture),
                            ),
                            _ => continue,
                        };
                        let Some(tex_bg) = tex_bg else {
                            continue;
                        };
                        if active_fmt != Some(fmt) {
                            pass.set_pipeline(pipeline);
                            pass.set_bind_group(0, ctx.camera_bg, &[]);
                            active_fmt = Some(fmt);
                            last_tex_id = None;
                        }
                        if last_tex_id != Some(patch.texture.tile_id) {
                            pass.set_bind_group(2, tex_bg, &[]);
                            last_tex_id = Some(patch.texture.tile_id);
                        }
                        meshes.draw_indexed_patch(
                            &mut pass,
                            mesh,
                            &mut last_idx_key,
                            uniform_bg,
                            dyn_offset,
                        );
                    }
                }
            }
        }
    }

    if !prepared.mask_offsets.is_empty()
        && let Some(qa) = qa
        && let Some(mask_view) = ctx.scratch.mask_view()
    {
        // Tri-state QA mask scratch: cleared to `0u` (clear / uncovered).
        let attachments = [color_clear_attachment(mask_view, wgpu::Color::TRANSPARENT)];
        let mut pass = begin_color_only_pass(
            encoder,
            "band-math R8Uint tri-state QA mask scratch pass",
            &attachments,
        );
        pass.set_scissor_rect(sx, sy, sw, sh);
        pass.set_pipeline(&ctx.pipelines.mask_u8);
        pass.set_bind_group(0, ctx.camera_bg, &[]);
        record_scratch_single_patches(
            meshes,
            &mut pass,
            &qa.warp.patches,
            &prepared.mask_offsets,
            ctx.arena,
            UniformSlot::ScratchMask,
            |t| ctx.bind_groups.get_uint(t),
        );
    }

    true
}

/// Fill `views` (`1..=4` `R32Float` targets) with quiet-NaN across `scissor`
/// (used to initialize Epoch A's `float_views[n]` reduction target before
/// `LoadOp::Load` passes).
pub(super) fn clear_float_scratch_to_nan<'a>(
    encoder: &mut wgpu::CommandEncoder,
    scissor: [u32; 4],
    views: &[wgpu::TextureView],
    ctx: &ScratchPassCtx<'a>,
) {
    let [sx, sy, sw, sh] = scissor;
    let (attachments, n) = float_clear_attachments(views, views.len());
    if n == 0 {
        return;
    }
    let mut pass = begin_color_only_pass(encoder, "scratch quiet-NaN clear", &attachments[..n]);
    pass.set_scissor_rect(sx, sy, sw, sh);
    pass.set_pipeline(ctx.pipelines.clear_for_count(n));
    pass.set_bind_group(0, ctx.scratch.nan_clear_bind_group(), &[]);
    pass.draw(0..3, 0..1);
}
