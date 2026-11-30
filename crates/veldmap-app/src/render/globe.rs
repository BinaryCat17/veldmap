//! Standalone offscreen `wgpu` WGS84 quadtree globe renderer (`GlobeRenderer`).
//!
//! Renders in two distinct phases:
//! 1. **Pass 1 (Opaque globe body):** `Rgba8UnormSrgb` color clear (`COPY_SRC`
//!    for clean-frame PNG export readback) + `Depth32Float` Reverse-Z
//!    (`TRANSIENT_ATTACHMENT`, `StoreOp::Discard`).
//! 2. **Pass 2 (Segmented depth-less post-body overlays, Band Math / Temporal
//!    scratch passes, split-screen swipe scissors, vectors & procedural
//!    graticule):** `depth_stencil_attachment: None`, `LoadOp::Load` over the
//!    globe body. Consecutive direct display / scientific (`R32Float`) /
//!    categorical (`R8Uint`/`R16Uint`) warp meshes batch together, while each
//!    multi-asset `BandMath`, dual-epoch `TemporalDiff`, or `TemporalCrossFade`
//!    layer interleaves lazy shared `R32Float` + `R8Uint` `QA` +
//!    `Rgba8UnormSrgb` scratch passes ([`super::scratch::ScratchTargetPool`])
//!    and a scissored fullscreen composite in exact painter's order (intersected
//!    with [`super::swipe::ResolvedSwipe`] before scratch passes) before
//!    restoring the full viewport scissor for draped vectors and the procedural
//!    graticule.

use veldmap_core::tile::{POLAR_R_CAP, PixelFormat};

use super::CLEAR_COLOR_LINEAR;
use super::bind_groups::TileBindGroupCache;
use super::graticule::{TILE_KIND_GEO, tile_graticule_uniform};
use super::mesh::TileMeshCache;
use super::overlay::{OverlayRenderer, ScratchPassCtx, begin_color_only_pass};
use super::pipelines::GlobePipelines;
use super::readback::{OffscreenReadback, encode_offscreen_readback};
use super::scratch::ScratchDemand;
use super::snapshot::{DrawOverlayContent, DrawSnapshot};
use super::swipe::ResolvedSwipe;
use super::uniforms::{CameraUniform, TileUniform, UniformSlot, XyzOverlayUniform};
use super::vector::VectorRenderer;
use super::viewport::{RenderParams, ViewportState};

/// Standalone offscreen `wgpu` WGS84 quadtree globe renderer.
pub struct GlobeRenderer {
    pipelines: GlobePipelines,
    /// Shared static quadtree index buffer + bounded LRU cache of per-tile
    /// CPU `f64` RTC vertex buffers.
    meshes: TileMeshCache,
    /// Extracted post-body warp-mesh overlay renderer.
    overlay: OverlayRenderer,
    /// Post-body draped vector geometry renderer (GeoJSON, measurements, and
    /// STAC AOI / footprints / highlights).
    vector: VectorRenderer,
    /// Per-frame dynamic uniform byte offsets for `snapshot.tiles`.
    tile_uniform_offsets: Vec<u32>,
    /// Per-frame dynamic uniform byte offsets for all tiles across
    /// `snapshot.xyz_overlays` in draw order.
    xyz_overlay_uniform_offsets: Vec<u32>,
    viewport: ViewportState,
}

impl GlobeRenderer {
    /// Create a `GlobeRenderer` using the hoisted [`TileBindGroupCache`]
    /// (stored in `egui_wgpu::CallbackResources` in the app, or owned by a
    /// test harness in headless tests).
    pub fn new(
        device: &wgpu::Device,
        target_format: wgpu::TextureFormat,
        shared_bind_groups: &TileBindGroupCache,
    ) -> Self {
        let pipelines = GlobePipelines::new(device, target_format, shared_bind_groups);
        let meshes = TileMeshCache::new(device);
        let overlay = OverlayRenderer::new(device, &pipelines.layouts.palette_uniform_layout);
        let vector = VectorRenderer::new();
        let viewport = ViewportState::new(device, target_format, &pipelines);

        Self {
            pipelines,
            meshes,
            overlay,
            vector,
            tile_uniform_offsets: Vec::new(),
            xyz_overlay_uniform_offsets: Vec::new(),
            viewport,
        }
    }

    /// Ensure the offscreen target matches `(params.width, params.height)`
    /// clamped to device limits and re-render the globe if the target or draw
    /// snapshot changed, sharing the hoisted `bind_groups` cache.
    pub fn render_if_dirty(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        params: RenderParams<'_>,
        bind_groups: &mut TileBindGroupCache,
    ) -> bool {
        bind_groups.sweep_stale();
        if params.width == 0 || params.height == 0 {
            self.viewport.release_targets();
            return false;
        }
        let max_dim = device.limits().max_texture_dimension_2d;
        let width = params.width.clamp(1, max_dim);
        let height = params.height.clamp(1, max_dim);
        let resolved_swipe = params
            .swipe
            .map(|state| ResolvedSwipe::from_state(state, width));

        if self
            .viewport
            .is_clean_for(width, height, params.snapshot, resolved_swipe)
        {
            return false;
        }

        self.viewport
            .ensure_offscreen(device, &self.pipelines, width, height);
        let mut scratch_demand = ScratchDemand::NONE;
        for layer in &params.snapshot.overlays {
            scratch_demand = scratch_demand.merge(layer.scratch_requirements());
        }
        self.viewport.ensure_scratch(
            device,
            queue,
            &self.pipelines.scratch,
            width,
            height,
            scratch_demand,
        );
        self.prepare_tile_resources(device, queue, bind_groups, params.snapshot);
        self.upload_uniforms(
            device,
            queue,
            width,
            height,
            params.snapshot,
            resolved_swipe,
        );
        self.record_offscreen_passes(encoder, bind_groups, params.snapshot, resolved_swipe);
        self.viewport
            .mark_rendered(width, height, params.snapshot, resolved_swipe);
        true
    }

    /// Encode a `256 B`-aligned GPU-to-CPU copy of the current offscreen
    /// `Rgba8UnormSrgb` color texture into a `MAP_READ` staging buffer.
    ///
    /// Works identically on both freshly rendered and clean frames
    /// (`is_clean_for == true`) whenever an offscreen target is allocated.
    pub fn encode_offscreen_readback(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
    ) -> Option<OffscreenReadback> {
        let target = self.viewport.offscreen()?;
        encode_offscreen_readback(device, encoder, target)
    }

    /// Drop offscreen color/depth and Band Math scratch targets immediately
    /// when the viewport collapses/minimizes.
    pub fn release_viewport_targets(&mut self) {
        self.viewport.release_targets();
    }

    /// Currently allocated viewport scratch target VRAM in bytes (0 when no
    /// analytical Band Math layer is visible).
    #[cfg(any(test, feature = "test-support"))]
    pub fn scratch_vram_bytes(&self) -> usize {
        self.viewport.scratch_vram_bytes()
    }

    /// Cumulative `(geometry_pack_count, style_write_count)` uploaded by
    /// `VectorRenderer` for verifying `< 1 ms` style-only `queue.write_buffer`
    /// updates without geometry repacking.
    #[cfg(any(test, feature = "test-support"))]
    pub const fn vector_upload_counts(&self) -> (u64, u64) {
        self.vector.upload_counts()
    }

    /// Record the 1:1 `FilterMode::Nearest` composite draw into an existing
    /// render pass targeting the configured swapchain format.
    pub fn composite_into(&self, render_pass: &mut wgpu::RenderPass<'_>) {
        let Some(target) = self.viewport.offscreen() else {
            return;
        };
        self.viewport.mark_presented();
        render_pass.set_pipeline(&self.pipelines.composite.pipeline);
        render_pass.set_bind_group(0, &target.composite_bind_group, &[]);
        render_pass.draw(0..3, 0..1);
    }

    fn prepare_tile_resources(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        bind_groups: &mut TileBindGroupCache,
        snapshot: &DrawSnapshot,
    ) {
        self.meshes.prepare_for_tiles(
            device,
            snapshot.grid_cells,
            &snapshot.tiles,
            &snapshot.xyz_overlays,
        );
        bind_groups.begin_mrt_frame();

        for draw in &snapshot.tiles {
            if let Some(gpu_tile) = &draw.texture {
                bind_groups.ensure(device, gpu_tile);
            }
        }
        for layer in &snapshot.xyz_overlays {
            for draw in &layer.tiles {
                bind_groups.ensure(device, &draw.texture);
            }
        }

        self.overlay.prepare_resources(
            device,
            &self.pipelines.layouts.palette_uniform_layout,
            bind_groups,
            snapshot,
        );
        self.vector.prepare_resources(device, queue, snapshot);
    }

    fn upload_uniforms(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        width: u32,
        height: u32,
        snapshot: &DrawSnapshot,
        swipe: Option<ResolvedSwipe>,
    ) {
        let aspect = f64::from(width) / f64::from(height.max(1));
        let vp = snapshot.camera.view_projection(aspect);
        let eye = snapshot.camera.eye_ecef();

        let cam_uniform = CameraUniform {
            view_proj: vp.as_mat4().to_cols_array_2d(),
            grid_step_deg: snapshot.grid_step_deg as f32,
            grid_width_px: snapshot.grid_width_px,
            polar_r_cap: POLAR_R_CAP as f32,
            _pad0: 0.0,
        };
        queue.write_buffer(
            self.viewport.camera_buffer(),
            0,
            bytemuck::bytes_of(&cam_uniform),
        );

        let arena = self.viewport.uniform_arena_mut();
        arena.reset();
        self.tile_uniform_offsets.clear();
        self.xyz_overlay_uniform_offsets.clear();

        let step_deg = snapshot.grid_step_deg.max(1e-6);
        for draw in &snapshot.tiles {
            let offset_eye = (draw.visible.origin_ecef_m - eye).as_vec3().to_array();
            let (tile_kind, grid_anchor) = if snapshot.show_graticule {
                let cached_anchor = self.meshes.peek(&draw.visible.id).map(|m| m.grid_anchor);
                tile_graticule_uniform(draw.visible.id, cached_anchor, step_deg)
            } else {
                (TILE_KIND_GEO, [0.0; 4])
            };

            let u = TileUniform {
                offset_eye,
                tile_kind,
                uv_rect: draw.uv_rect,
                grid_anchor,
            };
            self.tile_uniform_offsets.push(arena.push(&u));
        }

        for layer in &snapshot.xyz_overlays {
            let opacity = layer.opacity.clamp(0.0, 1.0);
            for draw in &layer.tiles {
                let offset_eye = (draw.visible.origin_ecef_m - eye).as_vec3().to_array();
                let u = XyzOverlayUniform {
                    offset_eye,
                    opacity,
                    uv_rect: draw.uv_rect,
                };
                self.xyz_overlay_uniform_offsets.push(arena.push(&u));
            }
        }

        self.overlay
            .push_uniforms(arena, snapshot, eye, width, height, swipe);
        self.vector
            .push_uniforms(arena, snapshot, eye, width, height);

        arena.flush(device, queue);
    }

    fn record_body_pass<'a>(
        &'a self,
        pass: &mut wgpu::RenderPass<'a>,
        bind_groups: &'a TileBindGroupCache,
        snapshot: &DrawSnapshot,
    ) {
        let mut last_textured: Option<bool> = None;
        let mut last_tex_id: Option<u64> = None;
        let full_indices = self.meshes.full_indices();
        let arena = self.viewport.uniform_arena();

        for (draw, &dyn_offset) in snapshot.tiles.iter().zip(self.tile_uniform_offsets.iter()) {
            let Some(mesh) = self.meshes.peek(&draw.visible.id) else {
                continue;
            };
            pass.set_vertex_buffer(0, mesh.buffer.slice(..));
            pass.set_bind_group(1, arena.bind_group(UniformSlot::Tile), &[dyn_offset]);

            if let Some(gpu_tile) = &draw.texture
                && let Some(tex_bg) = bind_groups.get(gpu_tile, PixelFormat::Rgba8UnormSrgb)
            {
                if last_textured != Some(true) {
                    pass.set_pipeline(&self.pipelines.body.textured);
                    last_textured = Some(true);
                }
                if last_tex_id != Some(gpu_tile.tile_id) {
                    pass.set_bind_group(2, tex_bg, &[]);
                    last_tex_id = Some(gpu_tile.tile_id);
                }
            } else if last_textured != Some(false) {
                pass.set_pipeline(&self.pipelines.body.ellipsoid);
                last_textured = Some(false);
                last_tex_id = None;
            }
            pass.draw_indexed(full_indices.clone(), 0, 0..1);
        }
    }

    fn record_graticule_pass<'a>(
        &'a self,
        pass: &mut wgpu::RenderPass<'a>,
        snapshot: &DrawSnapshot,
    ) {
        pass.set_pipeline(&self.pipelines.body.grid);
        pass.set_index_buffer(
            self.meshes.index_buffer().slice(..),
            wgpu::IndexFormat::Uint32,
        );
        let surface_indices = self.meshes.surface_indices();
        let arena = self.viewport.uniform_arena();

        for (draw, &dyn_offset) in snapshot.tiles.iter().zip(self.tile_uniform_offsets.iter()) {
            let Some(mesh) = self.meshes.peek(&draw.visible.id) else {
                continue;
            };
            pass.set_vertex_buffer(0, mesh.buffer.slice(..));
            pass.set_bind_group(1, arena.bind_group(UniformSlot::Tile), &[dyn_offset]);
            pass.draw_indexed(surface_indices.clone(), 0, 0..1);
        }
    }

    fn record_xyz_overlays_pass<'a>(
        &'a self,
        pass: &mut wgpu::RenderPass<'a>,
        bind_groups: &'a TileBindGroupCache,
        snapshot: &'a DrawSnapshot,
    ) {
        if snapshot.xyz_overlays.is_empty() {
            return;
        }
        pass.set_pipeline(&self.pipelines.body.xyz_overlay);
        pass.set_index_buffer(
            self.meshes.index_buffer().slice(..),
            wgpu::IndexFormat::Uint32,
        );
        // Use skirt-free `surface_indices` so transparent tiles never overlap
        // along downward perimeter skirts and create dark alpha seams.
        let surface_indices = self.meshes.surface_indices();
        let arena = self.viewport.uniform_arena();
        let mut last_tex_id: Option<u64> = None;
        let mut offset_cursor = 0usize;

        for layer in &snapshot.xyz_overlays {
            for draw in &layer.tiles {
                let dyn_offset = self.xyz_overlay_uniform_offsets[offset_cursor];
                offset_cursor += 1;
                let Some(mesh) = self.meshes.peek(&draw.visible.id) else {
                    continue;
                };
                let Some(tex_bg) = bind_groups.get(&draw.texture, PixelFormat::Rgba8UnormSrgb)
                else {
                    continue;
                };
                pass.set_vertex_buffer(0, mesh.buffer.slice(..));
                pass.set_bind_group(1, arena.bind_group(UniformSlot::XyzOverlay), &[dyn_offset]);
                if last_tex_id != Some(draw.texture.tile_id) {
                    pass.set_bind_group(2, tex_bg, &[]);
                    last_tex_id = Some(draw.texture.tile_id);
                }
                pass.draw_indexed(surface_indices.clone(), 0, 0..1);
            }
        }
    }

    fn record_vector_and_graticule_tail<'a>(
        &'a self,
        pass: &mut wgpu::RenderPass<'a>,
        bind_groups: &'a TileBindGroupCache,
        snapshot: &'a DrawSnapshot,
    ) {
        // Pass-2 transparent XYZ reference overlays render above analytical
        // rasters (unclipped across split-screen swipe halves) and below
        // draped vectors and the procedural graticule.
        self.record_xyz_overlays_pass(pass, bind_groups, snapshot);
        self.vector.record_pass(
            pass,
            &self.pipelines.vector,
            self.viewport.uniform_arena(),
            snapshot,
        );
        if snapshot.show_graticule {
            self.record_graticule_pass(pass, snapshot);
        }
    }

    fn record_opaque_body_pass(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        target: &super::viewport::OffscreenTarget,
        bind_groups: &TileBindGroupCache,
        snapshot: &DrawSnapshot,
    ) {
        let mut body_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("globe opaque body pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &target.color_srgb_view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(CLEAR_COLOR_LINEAR),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: &target.depth_view,
                depth_ops: Some(wgpu::Operations {
                    load: wgpu::LoadOp::Clear(0.0),
                    store: wgpu::StoreOp::Discard,
                }),
                stencil_ops: None,
            }),
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });

        body_pass.set_index_buffer(
            self.meshes.index_buffer().slice(..),
            wgpu::IndexFormat::Uint32,
        );
        body_pass.set_bind_group(0, self.viewport.camera_bind_group(), &[]);
        self.record_body_pass(&mut body_pass, bind_groups, snapshot);
    }

    fn record_direct_overlay_run<'a>(
        &'a self,
        pass: &mut wgpu::RenderPass<'a>,
        range: std::ops::Range<usize>,
        target_dims: [u32; 2],
        snapshot: &'a DrawSnapshot,
        swipe: Option<ResolvedSwipe>,
        bind_groups: &'a TileBindGroupCache,
    ) {
        let full_scissor = [0, 0, target_dims[0], target_dims[1]];
        let mut active_scissor = full_scissor;
        for idx in range {
            let layer = &snapshot.overlays[idx];
            let layer_scissor = match swipe {
                Some(sw) => sw.scissor_for_layer(layer.layer_id, target_dims[0], target_dims[1]),
                None => Some(full_scissor),
            };
            if let Some(scissor) = layer_scissor {
                if scissor != active_scissor {
                    pass.set_scissor_rect(scissor[0], scissor[1], scissor[2], scissor[3]);
                    active_scissor = scissor;
                }
                self.overlay.record_direct_layer(
                    pass,
                    idx,
                    layer,
                    &self.pipelines.overlay,
                    self.viewport.uniform_arena(),
                    bind_groups,
                );
            }
        }
        if active_scissor != full_scissor {
            pass.set_scissor_rect(0, 0, target_dims[0], target_dims[1]);
        }
    }

    fn record_post_body_passes(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        target: &super::viewport::OffscreenTarget,
        bind_groups: &TileBindGroupCache,
        snapshot: &DrawSnapshot,
        swipe: Option<ResolvedSwipe>,
    ) {
        let color_load_attachment = [Some(wgpu::RenderPassColorAttachment {
            view: &target.color_srgb_view,
            depth_slice: None,
            resolve_target: None,
            ops: wgpu::Operations {
                load: wgpu::LoadOp::Load,
                store: wgpu::StoreOp::Store,
            },
        })];
        let has_tail = !snapshot.xyz_overlays.is_empty()
            || !snapshot.vectors.is_empty()
            || snapshot.show_graticule;
        let mut tail_drawn = false;
        let mut layer_cursor = 0usize;
        let overlay_len = snapshot.overlays.len();
        let target_dims = [target.width, target.height];
        let full_scissor = [0, 0, target.width, target.height];

        while layer_cursor < overlay_len {
            // Zero-extra-VRAM intra-layer Epoch A <-> B swipe: composite Half A
            // (clipped to its half-plane) first, then reuse the exact same
            // scratch targets for Half B in a reopened `LoadOp::Load` pass.
            if let DrawOverlayContent::TemporalEpochSwipe(es) =
                &snapshot.overlays[layer_cursor].content
            {
                let swipe_idx = layer_cursor;
                layer_cursor += 1;
                for (half_idx, half_content) in [(0usize, &es.epoch_a), (1usize, &es.epoch_b)] {
                    if !self.overlay.swipe_half_has_work(swipe_idx, half_idx) {
                        continue;
                    }
                    let bm_ctx = if half_content.uses_scratch_passes() {
                        let Some(scratch) = self.viewport.scratch() else {
                            continue;
                        };
                        let ctx = ScratchPassCtx {
                            camera_bg: self.viewport.camera_bind_group(),
                            pipelines: &self.pipelines.scratch,
                            scratch,
                            arena: self.viewport.uniform_arena(),
                            bind_groups,
                        };
                        if !self.overlay.record_swipe_half_scratch(
                            encoder,
                            swipe_idx,
                            half_idx,
                            half_content,
                            &ctx,
                        ) {
                            continue;
                        }
                        Some(ctx)
                    } else {
                        None
                    };
                    let mut post_pass = begin_color_only_pass(
                        encoder,
                        if half_idx == 0 {
                            "globe intra-layer swipe Epoch A pass"
                        } else {
                            "globe intra-layer swipe Epoch B pass"
                        },
                        &color_load_attachment,
                    );
                    post_pass.set_bind_group(0, self.viewport.camera_bind_group(), &[]);
                    self.overlay.record_swipe_half_color(
                        &mut post_pass,
                        swipe_idx,
                        half_idx,
                        half_content,
                        target_dims,
                        &self.pipelines.overlay,
                        bm_ctx.as_ref(),
                        self.viewport.uniform_arena(),
                        bind_groups,
                    );
                }
                continue;
            }

            let scratch_to_composite = if snapshot.overlays[layer_cursor]
                .content
                .uses_scratch_passes()
            {
                let scratch_idx = layer_cursor;
                layer_cursor += 1;
                let Some(scratch) = self.viewport.scratch() else {
                    continue;
                };
                let bm_ctx = ScratchPassCtx {
                    camera_bg: self.viewport.camera_bind_group(),
                    pipelines: &self.pipelines.scratch,
                    scratch,
                    arena: self.viewport.uniform_arena(),
                    bind_groups,
                };
                let drawn = self.overlay.record_scratch_layer_passes(
                    encoder,
                    scratch_idx,
                    &snapshot.overlays[scratch_idx].content,
                    &bm_ctx,
                );
                if !drawn {
                    continue;
                }
                Some((scratch_idx, bm_ctx))
            } else {
                None
            };

            // Determine the contiguous direct-overlay run that follows so we
            // skip opening a `LoadOp::Load` pass altogether when every direct
            // layer in the run is clipped away by swipe and no scratch
            // composite or tail work belongs to this pass.
            let direct_start = layer_cursor;
            let mut any_visible_direct = false;
            while layer_cursor < overlay_len
                && matches!(
                    snapshot.overlays[layer_cursor].content,
                    DrawOverlayContent::Direct { .. }
                )
            {
                let layer_id = snapshot.overlays[layer_cursor].layer_id;
                let visible = swipe
                    .map_or(Some(full_scissor), |sw| {
                        sw.scissor_for_layer(layer_id, target.width, target.height)
                    })
                    .is_some();
                any_visible_direct |= visible;
                layer_cursor += 1;
            }
            let draw_tail_here = layer_cursor == overlay_len && has_tail;
            if scratch_to_composite.is_none() && !any_visible_direct && !draw_tail_here {
                continue;
            }

            let mut post_pass = begin_color_only_pass(
                encoder,
                "globe post-body overlay, vector & graticule pass",
                &color_load_attachment,
            );
            if let Some((scratch_idx, bm_ctx)) = scratch_to_composite {
                self.overlay.record_scratch_layer_composite(
                    &mut post_pass,
                    scratch_idx,
                    target.width,
                    target.height,
                    &bm_ctx,
                );
            }
            post_pass.set_bind_group(0, self.viewport.camera_bind_group(), &[]);
            self.record_direct_overlay_run(
                &mut post_pass,
                direct_start..layer_cursor,
                target_dims,
                snapshot,
                swipe,
                bind_groups,
            );
            if draw_tail_here {
                self.record_vector_and_graticule_tail(&mut post_pass, bind_groups, snapshot);
                tail_drawn = true;
            }
        }

        // If no overlay color pass reached the tail (zero overlays, or trailing
        // skipped/off-screen BandMath layers), record XYZ overlays, vectors & graticule once.
        if has_tail && !tail_drawn {
            let mut post_pass = begin_color_only_pass(
                encoder,
                "globe post-body overlay, vector & graticule pass",
                &color_load_attachment,
            );
            post_pass.set_bind_group(0, self.viewport.camera_bind_group(), &[]);
            self.record_vector_and_graticule_tail(&mut post_pass, bind_groups, snapshot);
        }
    }

    fn record_offscreen_passes(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        bind_groups: &TileBindGroupCache,
        snapshot: &DrawSnapshot,
        swipe: Option<ResolvedSwipe>,
    ) {
        let Some(target) = self.viewport.offscreen() else {
            return;
        };

        // Pass 1: Opaque WGS84 quadtree surface + downward skirts (Reverse-Z).
        self.record_opaque_body_pass(encoder, target, bind_groups, snapshot);

        // Pass 2: Segmented depth-less (`depth_stencil_attachment: None`,
        // `LoadOp::Load`) post-body overlays, Pass-2 XYZ overlays, vectors, and
        // procedural graticule.
        let has_post_work = !snapshot.overlays.is_empty()
            || !snapshot.xyz_overlays.is_empty()
            || !snapshot.vectors.is_empty()
            || snapshot.show_graticule;
        if has_post_work {
            self.record_post_body_passes(encoder, target, bind_groups, snapshot, swipe);
        }
    }
}
