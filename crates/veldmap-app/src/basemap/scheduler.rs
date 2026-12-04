//! Visible planetary basemap and Pass-2 transparent XYZ overlay tile candidate
//! collection, progressive intermediate pyramid scheduling, independent
//! `WebMercator` traversal, VRAM appetite capping, and bundled/live provider
//! scheduling for [`TileStreamManager`].

use std::collections::{HashMap, HashSet};

use veldmap_core::geo::Camera;
use veldmap_core::tile::{
    PlanetaryScheme, QuadTileId, QuadtreeConfig, TileKey, TilePriority, compose_uv_rect,
    traverse_non_polar,
};

use crate::gpu_tiles::{GpuTileCache, PendingUploads, display_tile_mip_bytes};
use crate::render::{DrawXyzOverlayLayer, DrawXyzOverlayTile};

use super::bundled::{BUNDLED_MAX_LEVEL, BUNDLED_POLAR_MAX_LEVEL, BUNDLED_TILE_PX};
use super::manager::TileStreamManager;
use super::policy::pass2_xyz_tile_key;

/// Emit progressive uncached intermediate ancestors stepping every 2 zoom
/// levels (`carrier + 2, carrier + 4, ...` up to `target_id.level - 1`, or
/// starting from `z = 2` when no carrier is resident) so rapid zooms sharpen
/// cleanly through middle levels instead of staying stuck on coarse mud.
///
/// Invokes `record(anc_key, prio, step)` where `step == 0` is the nearest
/// missing rung (`carrier + 2`), `step == 1` is `carrier + 4`, and so on.
fn emit_progressive_ancestors(
    target_id: QuadTileId,
    carrier_level: Option<u8>,
    dist_rank: u32,
    gpu_cache: &GpuTileCache,
    mut make_key: impl FnMut(QuadTileId) -> TileKey,
    mut record: impl FnMut(TileKey, TilePriority, u8),
) {
    let base_level = carrier_level.unwrap_or(0);
    if target_id.level <= base_level.saturating_add(1) {
        return;
    }
    let mut rung = base_level.saturating_add(2);
    let mut step = 0u8;
    while rung < target_id.level {
        let (anc_id, _) = target_id.clamp_to_level(rung);
        let anc_key = make_key(anc_id);
        if !gpu_cache.contains(&anc_key) {
            record(anc_key, TilePriority::coarse_ancestor(dist_rank), step);
        }
        rung = rung.saturating_add(2);
        step = step.saturating_add(1);
    }
}

#[derive(Default)]
struct ScheduledCandidates {
    bundled_candidates: Vec<(TileKey, bool, TilePriority)>,
    live_candidates: Vec<(TileKey, TilePriority)>,
}

impl TileStreamManager {
    pub(super) fn bundled_tile_byte_size() -> usize {
        display_tile_mip_bytes(BUNDLED_TILE_PX)
    }

    /// Run an independent non-polar `WebMercator` traversal for all visible
    /// Pass-2 transparent XYZ overlays (sharing `grid_cells` with Pass-1 so
    /// `TileMeshCache` deduplicates shared tiles), resolve warm premultiplied-
    /// alpha GPU carriers into [`DrawXyzOverlayLayer`]s, record active
    /// `carrier_keys`, and return prioritized Pass-2 live tile candidates
    /// (including progressive coarse ancestors) for unified scheduling.
    pub(crate) fn build_xyz_overlay_draws(
        &self,
        camera: &Camera,
        width_px: u32,
        height_px: u32,
        grid_cells: u32,
        gpu_cache: &mut GpuTileCache,
        carrier_keys: &mut HashSet<TileKey>,
    ) -> (Vec<DrawXyzOverlayLayer>, Vec<(TileKey, TilePriority)>) {
        let Some(max_level) = self
            .xyz_overlays
            .iter()
            .filter(|ov| ov.visible)
            .filter_map(|ov| ov.active_spec.as_ref().map(|s| s.max_level()))
            .max()
        else {
            return (Vec::new(), Vec::new());
        };

        let mut cfg = QuadtreeConfig::web_mercator(max_level);
        cfg.max_geom_level = cfg.max_geom_level.max(max_level);
        cfg.grid_cells = grid_cells.max(1);
        let visible_wm = traverse_non_polar(camera, width_px, height_px, &cfg);
        if visible_wm.is_empty() {
            return (Vec::new(), Vec::new());
        }

        let eye = camera.eye_ecef();
        let mut draw_layers = Vec::new();
        let mut live_priority_by_key: HashMap<TileKey, TilePriority> = HashMap::new();
        let mut record_live = |key: TileKey, prio: TilePriority| {
            live_priority_by_key
                .entry(key)
                .and_modify(|prev| *prev = prev.merge(prio))
                .or_insert(prio);
        };

        for ov in &self.xyz_overlays {
            if !ov.visible {
                continue;
            }
            let Some(spec) = &ov.active_spec else {
                continue;
            };
            let source_id = spec.source_id();
            let ov_max_level = spec.max_level();
            let mut layer_tiles = Vec::new();

            for &vis in &visible_wm {
                let (clamped_tex_id, clamp_uv) = vis.id.clamp_to_level(ov_max_level);
                let key = pass2_xyz_tile_key(source_id, clamped_tex_id);
                let dist_sq = vis.origin_ecef_m.distance_squared(eye);
                let dist_rank = TilePriority::dist_rank_from_dist_sq(dist_sq);
                record_live(key, TilePriority::leaf(dist_rank));

                let carrier_level =
                    if let Some((carrier_key, carrier_uv, gpu_tile)) = gpu_cache.carrier(&key) {
                        carrier_keys.insert(carrier_key);
                        layer_tiles.push(DrawXyzOverlayTile {
                            visible: vis,
                            texture: gpu_tile,
                            uv_rect: compose_uv_rect(carrier_uv, clamp_uv),
                        });
                        Some(carrier_key.level)
                    } else {
                        None
                    };

                emit_progressive_ancestors(
                    clamped_tex_id,
                    carrier_level,
                    dist_rank,
                    gpu_cache,
                    |anc_id| pass2_xyz_tile_key(source_id, anc_id),
                    |k, prio, _| record_live(k, prio),
                );
            }

            if !layer_tiles.is_empty() {
                draw_layers.push(DrawXyzOverlayLayer {
                    opacity: ov.opacity,
                    tiles: layer_tiles,
                });
            }
        }

        (draw_layers, live_priority_by_key.into_iter().collect())
    }

    /// Schedule missing visible Pass-1 tiles (identified purely by their
    /// planetary `QuadTileId`s) for both the bundled offline provider and the
    /// active live HTTP pipeline within `appetite_bytes`.
    #[cfg(test)]
    pub(crate) fn schedule_for_tiles(
        &mut self,
        visible_tex_ids: impl IntoIterator<Item = QuadTileId>,
        gpu_cache: &GpuTileCache,
        pending_uploads: &PendingUploads,
        appetite_bytes: usize,
    ) {
        self.schedule_for_prioritized_tiles(
            visible_tex_ids.into_iter().map(|id| (id, 0.0)),
            Vec::new(),
            gpu_cache,
            pending_uploads,
            appetite_bytes,
        );
    }

    /// Schedule missing visible Pass-1 basemap and Pass-2 transparent XYZ
    /// overlay tiles prioritized by pinned roots, center-first progressive
    /// coarse ancestors, and center-first visible leaves whenever VRAM
    /// appetite is constrained.
    ///
    /// Continues scheduling Pass-2 XYZ overlays even when Pass-1 is
    /// `EllipsoidOnly` (`!self.is_textured()`).
    pub(crate) fn schedule_for_prioritized_tiles(
        &mut self,
        visible_tiles: impl IntoIterator<Item = (QuadTileId, f64)>,
        pass2_live_candidates: Vec<(TileKey, TilePriority)>,
        gpu_cache: &GpuTileCache,
        pending_uploads: &PendingUploads,
        appetite_bytes: usize,
    ) {
        self.wanted_bundled.clear();
        self.wanted_live.clear();

        if !self.is_textured() && pass2_live_candidates.is_empty() {
            self.reconcile_providers(gpu_cache, pending_uploads);
            return;
        }

        let mut candidates = if self.is_textured() {
            self.collect_tile_candidates(visible_tiles, gpu_cache)
        } else {
            ScheduledCandidates::default()
        };
        if !pass2_live_candidates.is_empty() {
            candidates.live_candidates.extend(pass2_live_candidates);
        }

        let default_tile_bytes = Self::bundled_tile_byte_size();

        let (bundled_to_request, bundled_total_bytes) = self.plan_bundled_requests(
            candidates.bundled_candidates,
            gpu_cache,
            pending_uploads,
            default_tile_bytes,
            appetite_bytes,
        );

        if self.active_live_spec.is_some() || !candidates.live_candidates.is_empty() {
            self.admit_live_candidates(
                candidates.live_candidates,
                gpu_cache,
                default_tile_bytes,
                appetite_bytes.saturating_sub(bundled_total_bytes),
            );
        }

        self.reconcile_providers(gpu_cache, pending_uploads);

        for (key, priority) in bundled_to_request {
            self.bundled_provider.request(key, priority);
        }
    }

    fn collect_tile_candidates(
        &self,
        visible_tiles: impl IntoIterator<Item = (QuadTileId, f64)>,
        gpu_cache: &GpuTileCache,
    ) -> ScheduledCandidates {
        let mut out = ScheduledCandidates::default();
        let policy = self.carrier_policy();
        let mut bundled_by_key: HashMap<TileKey, (bool, TilePriority)> = HashMap::new();
        let mut record_bundled_candidate =
            |key: TileKey, is_polar: bool, priority: TilePriority| {
                bundled_by_key
                    .entry(key)
                    .and_modify(|(polar, prev)| {
                        *polar |= is_polar;
                        *prev = prev.merge(priority);
                    })
                    .or_insert((is_polar, priority));
            };

        if let Some(spec) = &self.active_live_spec {
            let mut live_priority_by_key: HashMap<TileKey, TilePriority> = HashMap::new();
            let mut record_live_key = |live_key: TileKey, priority: TilePriority| {
                live_priority_by_key
                    .entry(live_key)
                    .and_modify(|prev| *prev = prev.merge(priority))
                    .or_insert(priority);
            };

            for (tex_id, dist_sq) in visible_tiles {
                let dist_rank = TilePriority::dist_rank_from_dist_sq(dist_sq);
                if matches!(tex_id.scheme, PlanetaryScheme::PolarCap { .. }) {
                    let (polar_id, _) = tex_id.clamp_to_level(BUNDLED_POLAR_MAX_LEVEL);
                    let primary_polar = policy.primary_key(polar_id);
                    let polar_prio = if polar_id.level == 0 {
                        TilePriority::PINNED_ROOT
                    } else {
                        TilePriority::leaf(dist_rank)
                    };
                    record_bundled_candidate(primary_polar, true, polar_prio);
                    if polar_id.level > 0 && primary_polar.decode_rev > 0 {
                        let (polar_root, _) = polar_id.clamp_to_level(0);
                        record_bundled_candidate(
                            policy.primary_key(polar_root),
                            true,
                            TilePriority::coarse_ancestor(dist_rank),
                        );
                    }
                } else {
                    let (clamped_live, _) = tex_id.clamp_to_level(spec.max_level());
                    let live_key = policy.primary_key(clamped_live);
                    let leaf_priority = if clamped_live.level == 0 {
                        TilePriority::PINNED_ROOT
                    } else {
                        TilePriority::leaf(dist_rank)
                    };
                    record_live_key(live_key, leaf_priority);

                    let carrier_level = gpu_cache.carrier_level(&live_key);
                    if carrier_level.is_none() {
                        if clamped_live.level > 0 {
                            let (root_id, _) = clamped_live.clamp_to_level(0);
                            record_live_key(policy.primary_key(root_id), TilePriority::PINNED_ROOT);
                        }
                        let (fb_id, _) = tex_id.clamp_to_level(BUNDLED_MAX_LEVEL);
                        if let Some(fb_key) = policy.fallback_key(fb_id) {
                            let fb_prio = if fb_id.level == 0 {
                                TilePriority::PINNED_ROOT
                            } else {
                                TilePriority::coarse_ancestor(dist_rank)
                            };
                            record_bundled_candidate(fb_key, false, fb_prio);
                        }
                    }
                }
            }

            out.live_candidates = live_priority_by_key.into_iter().collect();
        } else {
            for (tex_id, dist_sq) in visible_tiles {
                let is_polar = matches!(tex_id.scheme, PlanetaryScheme::PolarCap { .. });
                let dist_rank = TilePriority::dist_rank_from_dist_sq(dist_sq);
                let prio = if tex_id.level == 0 {
                    TilePriority::PINNED_ROOT
                } else {
                    TilePriority::leaf(dist_rank)
                };
                record_bundled_candidate(policy.primary_key(tex_id), is_polar, prio);
            }
        }

        out.bundled_candidates = bundled_by_key
            .into_iter()
            .map(|(k, (is_polar, prio))| (k, is_polar, prio))
            .collect();
        out
    }

    fn plan_bundled_requests(
        &mut self,
        mut bundled_candidates: Vec<(TileKey, bool, TilePriority)>,
        gpu_cache: &GpuTileCache,
        pending_uploads: &PendingUploads,
        default_tile_bytes: usize,
        total_appetite_bytes: usize,
    ) -> (Vec<(TileKey, TilePriority)>, usize) {
        if bundled_candidates.is_empty() {
            return (Vec::new(), 0);
        }
        let has_live_streams = self.active_live_spec.is_some() || self.has_active_xyz_overlays();
        let has_polar = bundled_candidates.iter().any(|(_, is_polar, _)| *is_polar);
        let bundled_budget_bytes = if has_live_streams {
            (total_appetite_bytes / 4).max(if has_polar { default_tile_bytes } else { 0 })
        } else {
            total_appetite_bytes
        };
        let bundled_cap_tiles = bundled_budget_bytes / default_tile_bytes;

        bundled_candidates.sort_by(|(ka, pa, prio_a), (kb, pb, prio_b)| {
            pb.cmp(pa)
                .then_with(|| prio_a.order_key(*ka).cmp(&prio_b.order_key(*kb)))
        });

        let mut to_request = Vec::new();
        let mut admitted_count = 0usize;
        for (key, _, priority) in bundled_candidates.into_iter().take(bundled_cap_tiles) {
            self.wanted_bundled
                .entry(key)
                .and_modify(|prev| *prev = prev.merge(priority))
                .or_insert(priority);
            admitted_count += 1;
            if !gpu_cache.contains(&key)
                && !pending_uploads.contains(&key)
                && !self.bundled_provider.is_in_flight(&key)
            {
                to_request.push((key, priority));
            }
        }

        let bundled_total_bytes = admitted_count.saturating_mul(default_tile_bytes);
        (to_request, bundled_total_bytes)
    }

    fn admit_live_candidates(
        &mut self,
        live_candidates: Vec<(TileKey, TilePriority)>,
        gpu_cache: &GpuTileCache,
        default_tile_bytes: usize,
        live_appetite_bytes: usize,
    ) {
        let max_pass2_bytes = self
            .xyz_overlays
            .iter()
            .filter(|ov| ov.visible)
            .map(|ov| ov.observed_tile_bytes)
            .max()
            .unwrap_or(0);
        let live_tile_bytes = default_tile_bytes
            .max(self.observed_live_tile_bytes)
            .max(max_pass2_bytes);
        let live_tile_cap = live_appetite_bytes / live_tile_bytes;
        if live_tile_cap == 0 {
            return;
        }

        // 1. Separate pinned roots from visible leaves so peripheral coarse
        //    ancestors can never displace screen-center leaves from
        //    `wanted_live` under a tight `live_tile_cap`.
        let mut root_map: HashMap<TileKey, TilePriority> = HashMap::new();
        let mut leaf_map: HashMap<TileKey, TilePriority> = HashMap::new();
        for (key, prio) in live_candidates {
            if prio.is_pinned_root {
                leaf_map.remove(&key);
                root_map
                    .entry(key)
                    .and_modify(|prev| *prev = prev.merge(prio))
                    .or_insert(prio);
            } else if !prio.is_coarse_ancestor && !root_map.contains_key(&key) {
                leaf_map
                    .entry(key)
                    .and_modify(|prev| *prev = prev.merge(prio))
                    .or_insert(prio);
            }
        }

        let mut roots: Vec<(TileKey, TilePriority)> = root_map.into_iter().collect();
        roots.sort_by_key(|&(k, prio)| prio.order_key(k));
        let mut admitted_roots = 0usize;
        for (k, prio) in roots.into_iter().take(live_tile_cap) {
            self.wanted_live
                .entry(k)
                .and_modify(|prev| *prev = prev.merge(prio))
                .or_insert(prio);
            admitted_roots += 1;
        }

        let remaining_leaf_cap = live_tile_cap.saturating_sub(admitted_roots);
        let mut leaves: Vec<(TileKey, TilePriority)> = leaf_map.into_iter().collect();
        leaves.sort_by_key(|&(k, prio)| prio.order_key(k));
        let mut admitted_leaves: Vec<(TileKey, TilePriority)> =
            Vec::with_capacity(remaining_leaf_cap.min(leaves.len()));
        for (k, prio) in leaves.into_iter().take(remaining_leaf_cap) {
            self.wanted_live
                .entry(k)
                .and_modify(|prev| *prev = prev.merge(prio))
                .or_insert(prio);
            admitted_leaves.push((k, prio));
        }

        if admitted_leaves.is_empty() {
            return;
        }

        // 2. Emit progressive coarse ancestors ONLY for admitted leaves within
        //    a bounded progressive sub-budget (`live_tile_cap` new entries),
        //    prioritizing the nearest missing rung (`carrier + 2`) for center
        //    leaves first without displacing any admitted leaf.
        let mut ancestor_map: HashMap<TileKey, (u8, TilePriority)> = HashMap::new();
        for &(leaf_key, leaf_prio) in &admitted_leaves {
            let Some(target_id) = leaf_key.quad_id() else {
                continue;
            };
            let carrier_level = gpu_cache.carrier_level(&leaf_key);
            emit_progressive_ancestors(
                target_id,
                carrier_level,
                leaf_prio.dist_rank,
                gpu_cache,
                |anc_id| TileKey {
                    level: anc_id.level,
                    x: anc_id.x,
                    y: anc_id.y,
                    ..leaf_key
                },
                |anc_key, anc_prio, step| {
                    ancestor_map
                        .entry(anc_key)
                        .and_modify(|(prev_step, prev_prio)| {
                            *prev_step = (*prev_step).min(step);
                            *prev_prio = prev_prio.merge(anc_prio);
                        })
                        .or_insert((step, anc_prio));
                },
            );
        }

        let mut ancestors: Vec<(TileKey, u8, TilePriority)> = ancestor_map
            .into_iter()
            .map(|(k, (step, prio))| (k, step, prio))
            .collect();
        ancestors.sort_by_key(|&(k, step, prio)| (step, prio.order_key(k)));

        let mut admitted_new_ancestors = 0usize;
        for (k, _, prio) in ancestors {
            if let Some(existing) = self.wanted_live.get_mut(&k) {
                *existing = existing.merge(prio);
                continue;
            }
            if admitted_new_ancestors >= live_tile_cap {
                break;
            }
            self.wanted_live.insert(k, prio);
            admitted_new_ancestors += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use veldmap_core::tile::SourceId;

    use super::*;

    #[test]
    fn emit_progressive_ancestors_steps_every_two_levels_above_current_carrier() {
        let gpu_cache = GpuTileCache::new(1024 * 1024);
        let src = SourceId::from_stable_key("prog-test");
        let target = QuadTileId {
            scheme: PlanetaryScheme::WebMercator,
            level: 10,
            x: 512,
            y: 340,
        };
        let rank = TilePriority::dist_rank_from_dist_sq(100.0);

        let collect_levels = |carrier_level: Option<u8>| -> Vec<u8> {
            let mut out = Vec::new();
            emit_progressive_ancestors(
                target,
                carrier_level,
                rank,
                &gpu_cache,
                |id| TileKey::display_quad(src, id),
                |k, prio, step| {
                    assert_eq!(prio, TilePriority::coarse_ancestor(rank));
                    assert_eq!(step as usize, out.len());
                    out.push(k.level);
                },
            );
            out
        };

        assert_eq!(collect_levels(None), vec![2, 4, 6, 8]);
        assert_eq!(collect_levels(Some(0)), vec![2, 4, 6, 8]);
        assert_eq!(collect_levels(Some(2)), vec![4, 6, 8]);
        assert_eq!(collect_levels(Some(4)), vec![6, 8]);
        assert_eq!(collect_levels(Some(6)), vec![8]);
        assert_eq!(collect_levels(Some(8)), Vec::<u8>::new());
        assert_eq!(collect_levels(Some(9)), Vec::<u8>::new());
        assert_eq!(collect_levels(Some(10)), Vec::<u8>::new());
    }
}
