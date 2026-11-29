//! Warp-mesh vertex layout, shared per-density index buffers, and bounded LRU
//! vertex-buffer cache ([`OverlayMeshPool`]) for direct and `BandMath` raster
//! overlay passes.

use std::collections::HashMap;

use bytemuck::{Pod, Zeroable};
use veldmap_core::glam::DVec3;
use veldmap_core::tile::{MAX_WARP_SEGMENTS, build_relief_warp_patch, build_warp_patch};
use wgpu::util::DeviceExt;

use super::super::mesh_cache::{
    DEFAULT_MESH_CACHE_BYTES, ElasticMeshCache, push_grid_quad_indices,
};
use super::super::snapshot::{
    DrawOverlayPatch, OverlayMeshKey, OverlayVertexLayout, WarpPatchSetRef,
};

#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub(in crate::render) struct OverlayVertex {
    rel_pos: [f32; 3],
    normal: [f32; 3],
    uv: [f32; 2],
}

const _: () = {
    assert!(std::mem::size_of::<OverlayVertex>() == 32);
};

impl OverlayVertex {
    pub(in crate::render) const LAYOUT: wgpu::VertexBufferLayout<'static> =
        wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<Self>() as wgpu::BufferAddress,
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: &wgpu::vertex_attr_array![
                0 => Float32x3,
                1 => Float32x3,
                2 => Float32x2,
            ],
        };
}

/// 56 B DEM terrain relief vertex carrying per-vertex contravariant 3D ECEF
/// dual tangent vectors `[T^x, T^y]` (`base-px / m`), invariant across clipped
/// edge cells and carrier LOD upgrades.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub(in crate::render) struct ReliefVertex {
    rel_pos: [f32; 3],
    normal: [f32; 3],
    uv: [f32; 2],
    tangent_x: [f32; 3],
    tangent_y: [f32; 3],
}

const _: () = {
    assert!(std::mem::size_of::<ReliefVertex>() == 56);
};

impl ReliefVertex {
    pub(in crate::render) const LAYOUT: wgpu::VertexBufferLayout<'static> =
        wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<Self>() as wgpu::BufferAddress,
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: &wgpu::vertex_attr_array![
                0 => Float32x3,
                1 => Float32x3,
                2 => Float32x2,
                3 => Float32x3,
                4 => Float32x3,
            ],
        };
}

pub(super) fn clamp_warp_segments(segments: u32) -> u32 {
    segments.clamp(1, MAX_WARP_SEGMENTS)
}

pub(super) struct CachedOverlayMesh {
    pub(super) buffer: wgpu::Buffer,
    pub(super) origin_ecef_m: DVec3,
    pub(super) segments: u32,
    pub(super) flip_winding: bool,
}

/// Manages shared per-density index buffers and the elastic LRU cache of
/// per-cell RTC warp-mesh vertex buffers.
pub(super) struct OverlayMeshPool {
    index_buffers: HashMap<(u32, bool), (wgpu::Buffer, u32)>,
    meshes: ElasticMeshCache<OverlayMeshKey, CachedOverlayMesh>,
}

impl OverlayMeshPool {
    pub(super) fn new() -> Self {
        Self {
            index_buffers: HashMap::new(),
            meshes: ElasticMeshCache::new(DEFAULT_MESH_CACHE_BYTES),
        }
    }

    pub(super) fn relax_to_default(&mut self) {
        self.meshes.relax_to_default();
    }

    pub(super) fn begin_frame<'a>(
        &mut self,
        needed_bytes: usize,
        live_keys: impl Iterator<Item = &'a OverlayMeshKey>,
    ) {
        self.meshes.begin_frame(needed_bytes, live_keys);
    }

    pub(super) fn end_frame(&mut self, needed_bytes: usize) {
        self.meshes.end_frame(needed_bytes);
    }

    pub(super) fn peek(&self, key: &OverlayMeshKey) -> Option<&CachedOverlayMesh> {
        self.meshes.peek(key)
    }

    pub(super) fn index_buffer(&self, key: &(u32, bool)) -> Option<&(wgpu::Buffer, u32)> {
        self.index_buffers.get(key)
    }

    /// Accumulate vertex-buffer byte demand and live mesh keys for one warp
    /// patch set (accounting `32 B/vertex` for standard meshes and `56 B/vertex`
    /// for terrain relief meshes).
    pub(super) fn account_patch_set(
        set: WarpPatchSetRef<'_>,
        needed_bytes: &mut usize,
        live_keys: &mut Vec<OverlayMeshKey>,
    ) {
        let side = (clamp_warp_segments(set.segments) + 1) as usize;
        let verts_per_patch = side * side;
        for patch in set.patches {
            *needed_bytes = needed_bytes.saturating_add(
                verts_per_patch.saturating_mul(patch.mesh_key.layout.vertex_bytes()),
            );
            live_keys.push(patch.mesh_key);
        }
    }

    fn ensure_index_buffer(&mut self, device: &wgpu::Device, segments: u32, flip_winding: bool) {
        let segs = clamp_warp_segments(segments);
        if self.index_buffers.contains_key(&(segs, flip_winding)) {
            return;
        }
        let mut indices = Vec::with_capacity((segs * segs * 6) as usize);
        push_grid_quad_indices(&mut indices, segs, flip_winding);
        let count = indices.len() as u32;
        let buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("overlay warp-mesh shared index buffer"),
            contents: bytemuck::cast_slice(&indices),
            usage: wgpu::BufferUsages::INDEX,
        });
        self.index_buffers
            .insert((segs, flip_winding), (buffer, count));
    }

    pub(super) fn ensure_patch_mesh(
        &mut self,
        device: &wgpu::Device,
        set: WarpPatchSetRef<'_>,
        patch: &DrawOverlayPatch,
    ) {
        let segs = clamp_warp_segments(set.segments);
        if self
            .meshes
            .peek(&patch.mesh_key)
            .is_some_and(|existing| existing.segments == segs)
        {
            return;
        }
        let (origin_ecef_m, built_segments, flip_winding, buffer, byte_size) = match patch
            .mesh_key
            .layout
        {
            OverlayVertexLayout::Standard => {
                let warp = build_warp_patch(
                    set.frame,
                    set.image_width,
                    set.image_height,
                    patch.cell_rect,
                    segs,
                );
                self.ensure_index_buffer(device, warp.segments, warp.flip_winding);
                let Some(vertices) =
                    build_overlay_vertices(warp.segments, &warp.rel_positions, &warp.normals)
                else {
                    return;
                };
                let byte_size = std::mem::size_of_val(vertices.as_slice());
                let buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("overlay warp-mesh RTC vertex buffer"),
                    contents: bytemuck::cast_slice(&vertices),
                    usage: wgpu::BufferUsages::VERTEX,
                });
                (
                    warp.origin_ecef_m,
                    warp.segments,
                    warp.flip_winding,
                    buffer,
                    byte_size,
                )
            }
            OverlayVertexLayout::Relief => {
                let relief = build_relief_warp_patch(
                    set.frame,
                    set.image_width,
                    set.image_height,
                    patch.cell_rect,
                    segs,
                );
                self.ensure_index_buffer(device, relief.warp.segments, relief.warp.flip_winding);
                let Some(vertices) = build_relief_vertices(
                    relief.warp.segments,
                    &relief.warp.rel_positions,
                    &relief.warp.normals,
                    &relief.tangent_x,
                    &relief.tangent_y,
                ) else {
                    return;
                };
                let byte_size = std::mem::size_of_val(vertices.as_slice());
                let buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("relief warp-mesh 56 B RTC vertex buffer"),
                    contents: bytemuck::cast_slice(&vertices),
                    usage: wgpu::BufferUsages::VERTEX,
                });
                (
                    relief.warp.origin_ecef_m,
                    relief.warp.segments,
                    relief.warp.flip_winding,
                    buffer,
                    byte_size,
                )
            }
        };
        self.meshes.insert(
            patch.mesh_key,
            CachedOverlayMesh {
                buffer,
                origin_ecef_m,
                segments: built_segments,
                flip_winding,
            },
            byte_size,
        );
    }

    /// Bind index buffer (deduplicated), vertex buffer, dynamic uniform slot,
    /// and issue the indexed draw for `mesh`.
    pub(super) fn draw_indexed_patch<'a>(
        &'a self,
        pass: &mut wgpu::RenderPass<'a>,
        mesh: &'a CachedOverlayMesh,
        last_index_key: &mut Option<(u32, bool)>,
        uniform_bg: &'a wgpu::BindGroup,
        dyn_offset: u32,
    ) -> bool {
        let idx_key = (mesh.segments, mesh.flip_winding);
        let Some((idx_buf, idx_count)) = self.index_buffer(&idx_key) else {
            return false;
        };
        if *last_index_key != Some(idx_key) {
            pass.set_index_buffer(idx_buf.slice(..), wgpu::IndexFormat::Uint32);
            *last_index_key = Some(idx_key);
        }
        pass.set_vertex_buffer(0, mesh.buffer.slice(..));
        pass.set_bind_group(1, uniform_bg, &[dyn_offset]);
        pass.draw_indexed(0..*idx_count, 0, 0..1);
        true
    }
}

fn build_overlay_vertices(
    segments: u32,
    rel_positions: &[[f32; 3]],
    normals: &[[f32; 3]],
) -> Option<Vec<OverlayVertex>> {
    let side = (segments + 1) as usize;
    let total = side.checked_mul(side)?;
    if rel_positions.len() < total || normals.len() < total {
        return None;
    }
    let mut vertices = Vec::with_capacity(total);
    let inv = 1.0 / (segments as f32);
    for row in 0..side {
        let v = (row as f32) * inv;
        for col in 0..side {
            let u = (col as f32) * inv;
            let idx = row * side + col;
            vertices.push(OverlayVertex {
                rel_pos: rel_positions[idx],
                normal: normals[idx],
                uv: [u, v],
            });
        }
    }
    Some(vertices)
}

fn build_relief_vertices(
    segments: u32,
    rel_positions: &[[f32; 3]],
    normals: &[[f32; 3]],
    tangent_x: &[[f32; 3]],
    tangent_y: &[[f32; 3]],
) -> Option<Vec<ReliefVertex>> {
    let side = (segments + 1) as usize;
    let total = side.checked_mul(side)?;
    if rel_positions.len() < total
        || normals.len() < total
        || tangent_x.len() < total
        || tangent_y.len() < total
    {
        return None;
    }
    let mut vertices = Vec::with_capacity(total);
    let inv = 1.0 / (segments as f32);
    for row in 0..side {
        let v = (row as f32) * inv;
        for col in 0..side {
            let u = (col as f32) * inv;
            let idx = row * side + col;
            vertices.push(ReliefVertex {
                rel_pos: rel_positions[idx],
                normal: normals[idx],
                uv: [u, v],
                tangent_x: tangent_x[idx],
                tangent_y: tangent_y[idx],
            });
        }
    }
    Some(vertices)
}
