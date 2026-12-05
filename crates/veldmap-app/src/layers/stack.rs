//! Ordered [`LayerStack`] collection of draped raster overlays in painter's
//! order.

use std::collections::HashSet;

use veldmap_core::geo::CullFrustum;
use veldmap_core::tile::{SourceId, StreamKey, TileKey};

use crate::colormap::ColorbarInfo;
use crate::render::ScratchDemand;

use super::LayerId;
pub(super) use super::layer::OverlayLayer;

/// Ordered collection of draped raster overlays in painter's order.
#[derive(Default)]
pub(super) struct LayerStack {
    layers: Vec<OverlayLayer>,
}

impl LayerStack {
    pub(super) fn push(&mut self, layer: OverlayLayer) {
        self.layers.push(layer);
    }

    pub(super) fn remove(&mut self, id: LayerId) -> Option<OverlayLayer> {
        let idx = self.layers.iter().position(|l| l.id() == id)?;
        Some(self.layers.remove(idx))
    }

    pub(super) fn move_up(&mut self, id: LayerId) -> bool {
        let Some(idx) = self.layers.iter().position(|l| l.id() == id) else {
            return false;
        };
        if self.layers[idx].is_terrain_drape() {
            return false;
        }
        let Some(rel_next) = self.layers[idx + 1..]
            .iter()
            .position(|l| !l.is_terrain_drape())
        else {
            return false;
        };
        let target = idx + 1 + rel_next;
        let layer = self.layers.remove(idx);
        self.layers.insert(target, layer);
        true
    }

    pub(super) fn move_down(&mut self, id: LayerId) -> bool {
        let Some(idx) = self.layers.iter().position(|l| l.id() == id) else {
            return false;
        };
        if self.layers[idx].is_terrain_drape() || idx == 0 {
            return false;
        }
        let Some(target) = self.layers[..idx]
            .iter()
            .rposition(|l| !l.is_terrain_drape())
        else {
            return false;
        };
        let layer = self.layers.remove(idx);
        self.layers.insert(target, layer);
        true
    }

    pub(super) fn move_to_index(&mut self, id: LayerId, target_idx: usize) -> bool {
        let Some(idx) = self.layers.iter().position(|l| l.id() == id) else {
            return false;
        };
        let clamped = target_idx.min(self.layers.len().saturating_sub(1));
        if idx == clamped {
            return false;
        }
        let layer = self.layers.remove(idx);
        self.layers.insert(clamped, layer);
        true
    }

    pub(super) fn get(&self, id: LayerId) -> Option<&OverlayLayer> {
        self.layers.iter().find(|l| l.id() == id)
    }

    pub(super) fn get_mut(&mut self, id: LayerId) -> Option<&mut OverlayLayer> {
        self.layers.iter_mut().find(|l| l.id() == id)
    }

    pub(super) fn layers(&self) -> &[OverlayLayer] {
        &self.layers
    }

    pub(super) fn layers_mut(&mut self) -> &mut [OverlayLayer] {
        &mut self.layers
    }

    pub(super) fn count_sharing_source(&self, source_id: SourceId) -> usize {
        self.layers
            .iter()
            .filter(|l| l.has_source(source_id))
            .count()
    }

    pub(super) fn has_visible_source(&self, source_id: SourceId) -> bool {
        self.layers
            .iter()
            .any(|l| l.is_active() && l.has_source(source_id))
    }

    pub(super) fn max_scratch_requirements(&self) -> ScratchDemand {
        self.layers.iter().fold(ScratchDemand::NONE, |acc, layer| {
            acc.merge(layer.scratch_requirements())
        })
    }

    #[cfg(test)]
    pub(super) fn total_appetite_weight_bytes(&self) -> u64 {
        let mut seen: Vec<(StreamKey, u64)> = Vec::new();
        let mut logical_extra = 0u64;
        for layer in &self.layers {
            layer.contribute_appetite(&mut seen, &mut logical_extra);
        }
        seen.into_iter()
            .fold(logical_extra, |acc, (_, w)| acc.saturating_add(w))
    }

    /// Sum VRAM appetite weights strictly across active layers whose footprint
    /// intersects the current camera `frustum` so off-screen overlays never
    /// starve the basemap or on-screen layers.
    pub(super) fn visible_appetite_weight_bytes(
        &mut self,
        frustum: &CullFrustum,
        viewport_mpp: f64,
    ) -> u64 {
        let mut seen: Vec<(StreamKey, u64)> = Vec::new();
        let mut logical_extra = 0u64;
        for layer in &mut self.layers {
            if layer.intersects_frustum(frustum, viewport_mpp) {
                layer.contribute_appetite(&mut seen, &mut logical_extra);
            }
        }
        seen.into_iter()
            .fold(logical_extra, |acc, (_, w)| acc.saturating_add(w))
    }

    /// Iterate layers in effective visual top-to-bottom order (independent
    /// Terrain Drape layers first, followed by optical/analytical layers in
    /// reverse painter's order — exact inverse of `DrawSnapshot` render order).
    pub(super) fn iter_effective_top_to_bottom(&self) -> impl Iterator<Item = &OverlayLayer> {
        self.layers
            .iter()
            .rev()
            .filter(|l| l.is_terrain_drape())
            .chain(self.layers.iter().rev().filter(|l| !l.is_terrain_drape()))
    }

    pub(super) fn topmost_visible_source_pixel_size_m(&self) -> Option<(f64, f64)> {
        self.iter_effective_top_to_bottom()
            .find(|l| l.is_active() && !l.is_multiply_hillshade())
            .or_else(|| self.iter_effective_top_to_bottom().find(|l| l.is_active()))
            .and_then(OverlayLayer::source_pixel_size_m)
    }

    pub(super) fn topmost_colorbar_info(&self) -> Option<ColorbarInfo> {
        self.iter_effective_top_to_bottom()
            .find_map(OverlayLayer::colorbar_info)
    }

    pub(super) fn extend_pinned_root_streams(&self, out: &mut Vec<StreamKey>) {
        for layer in &self.layers {
            if layer.is_active() && layer.pin_root() {
                for stream in layer.streams() {
                    let key = stream.stream_key();
                    if !out.contains(&key) {
                        out.push(key);
                    }
                }
            }
        }
    }

    pub(super) fn extend_wanted_tile_sets<'a>(&'a self, out: &mut Vec<&'a HashSet<TileKey>>) {
        for layer in &self.layers {
            if layer.is_active() {
                for stream in layer.streams() {
                    if !stream.wanted().is_empty() {
                        out.push(stream.wanted());
                    }
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "stack_tests.rs"]
mod tests;
