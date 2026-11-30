//! Visible planetary basemap and Pass-2 transparent XYZ overlay tile candidate
//! collection, independent `WebMercator` traversal, VRAM appetite capping, and
//! bundled/live provider scheduling for [`TileStreamManager`].

use std::collections::{HashMap, HashSet};

use veldmap_core::geo::Camera;
use veldmap_core::tile::{
    PlanetaryScheme, QuadTileId, QuadtreeConfig, TileKey, compose_uv_rect, traverse_non_polar,
};

use crate::gpu_tiles::{GpuTileCache, PendingUploads, display_tile_mip_bytes};
use crate::render::{DrawXyzOverlayLayer, DrawXyzOverlayTile};

use super::bundled::{BUNDLED_MAX_LEVEL, BUNDLED_POLAR_MAX_LEVEL, BUNDLED_TILE_PX};
use super::manager::TileStreamManager;
use super::policy::pass2_xyz_tile_key;

#[derive(Default)]
struct ScheduledCandidates {
    bundled_candidates: Vec<(TileKey, bool)>,
    live_candidates: Vec<(TileKey, f64)>,
}

impl TileStreamManager {
    pub(super) fn bundled_tile_byte_size() -> usize {
        display_tile_mip_bytes(BUNDLED_TILE_PX)
    }

    /// Run an independent non-polar `WebMercator` traversal for all visible
    /// Pass-2 transparent XYZ overlays (sharing `grid_cells` with Pass-1 so
    /// `TileMeshCache` deduplicates shared tiles), resolve warm premultiplied-
    /// alpha GPU carriers into [`DrawXyzOverlayLayer`]s, record active
    /// `carrier_keys`, and return prioritized Pass-2 live tile candidates for
    /// unified scheduling.
    pub(crate) fn build_xyz_overlay_draws(
        &self,
        camera: &Camera,
        width_px: u32,
        height_px: u32,
        grid_cells: u32,
        gpu_cache: &mut GpuTileCache,
        carrier_keys: &mut HashSet<TileKey>,
    ) -> (Vec<DrawXyzOverlayLayer>, Vec<(TileKey, f64)>) {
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
        let mut live_dist_by_key: HashMap<TileKey, f64> = HashMap::new();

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
                let d = if dist_sq.is_finite() {
                    dist_sq
                } else {
                    f64::INFINITY
                };
                live_dist_by_key
                    .entry(key)
                    .and_modify(|prev| *prev = prev.min(d))
                    .or_insert(d);

                if let Some((carrier_key, carrier_uv, gpu_tile)) = gpu_cache.carrier(&key) {
                    carrier_keys.insert(carrier_key);
                    layer_tiles.push(DrawXyzOverlayTile {
                        visible: vis,
                        texture: gpu_tile,
                        uv_rect: compose_uv_rect(carrier_uv, clamp_uv),
                    });
                }
            }

            if !layer_tiles.is_empty() {
                draw_layers.push(DrawXyzOverlayLayer {
                    opacity: ov.opacity,
                    tiles: layer_tiles,
                });
            }
        }

        (draw_layers, live_dist_by_key.into_iter().collect())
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
    /// overlay tiles prioritized by squared ECEF distance from the camera eye
    /// (closest / screen-center tiles admitted before distant horizon tiles
    /// whenever VRAM appetite is constrained).
    ///
    /// Continues scheduling Pass-2 XYZ overlays even when Pass-1 is
    /// `EllipsoidOnly` (`!self.is_textured()`).
    pub(crate) fn schedule_for_prioritized_tiles(
        &mut self,
        visible_tiles: impl IntoIterator<Item = (QuadTileId, f64)>,
        pass2_live_candidates: Vec<(TileKey, f64)>,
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
                default_tile_bytes,
                appetite_bytes.saturating_sub(bundled_total_bytes),
            );
        }

        self.reconcile_providers(gpu_cache, pending_uploads);

        for key in bundled_to_request {
            self.bundled_provider.request(key);
        }
    }

    fn collect_tile_candidates(
        &self,
        visible_tiles: impl IntoIterator<Item = (QuadTileId, f64)>,
        gpu_cache: &GpuTileCache,
    ) -> ScheduledCandidates {
        let mut out = ScheduledCandidates::default();
        let policy = self.carrier_policy();
        let mut seen_bundled: HashSet<TileKey> = HashSet::new();
        let mut record_bundled_candidate = |key: TileKey, is_polar: bool| {
            if seen_bundled.insert(key) {
                out.bundled_candidates.push((key, is_polar));
            }
        };

        if let Some(spec) = &self.active_live_spec {
            let mut live_dist_by_key: HashMap<TileKey, f64> = HashMap::new();
            let mut record_live_key = |live_key: TileKey, dist_sq: f64| {
                let d = if dist_sq.is_finite() {
                    dist_sq
                } else {
                    f64::INFINITY
                };
                live_dist_by_key
                    .entry(live_key)
                    .and_modify(|prev| *prev = prev.min(d))
                    .or_insert(d);
            };

            for (tex_id, dist_sq) in visible_tiles {
                if matches!(tex_id.scheme, PlanetaryScheme::PolarCap { .. }) {
                    let (polar_id, _) = tex_id.clamp_to_level(BUNDLED_POLAR_MAX_LEVEL);
                    let primary_polar = policy.primary_key(polar_id);
                    record_bundled_candidate(primary_polar, true);
                    if polar_id.level > 0 && primary_polar.decode_rev > 0 {
                        let (polar_root, _) = polar_id.clamp_to_level(0);
                        record_bundled_candidate(policy.primary_key(polar_root), true);
                    }
                } else {
                    let (clamped_live, _) = tex_id.clamp_to_level(spec.max_level());
                    let live_key = policy.primary_key(clamped_live);
                    record_live_key(live_key, dist_sq);

                    let carrier_level = gpu_cache.carrier_level(&live_key);
                    if carrier_level.is_none() {
                        if clamped_live.level > 0 {
                            let (root_id, _) = clamped_live.clamp_to_level(0);
                            record_live_key(policy.primary_key(root_id), 0.0);
                        }
                        let (fb_id, _) = tex_id.clamp_to_level(BUNDLED_MAX_LEVEL.min(2));
                        if let Some(fb_key) = policy.fallback_key(fb_id) {
                            record_bundled_candidate(fb_key, false);
                        }
                    }
                    if clamped_live.level > 2 && carrier_level.is_none_or(|lvl| lvl < 2) {
                        let (coarse_id, _) = clamped_live.clamp_to_level(2);
                        record_live_key(policy.primary_key(coarse_id), dist_sq);
                    }
                }
            }

            out.live_candidates = live_dist_by_key.into_iter().collect();
        } else {
            for (tex_id, _) in visible_tiles {
                let is_polar = matches!(tex_id.scheme, PlanetaryScheme::PolarCap { .. });
                record_bundled_candidate(policy.primary_key(tex_id), is_polar);
            }
        }

        out
    }

    fn plan_bundled_requests(
        &mut self,
        mut bundled_candidates: Vec<(TileKey, bool)>,
        gpu_cache: &GpuTileCache,
        pending_uploads: &PendingUploads,
        default_tile_bytes: usize,
        total_appetite_bytes: usize,
    ) -> (Vec<TileKey>, usize) {
        if bundled_candidates.is_empty() {
            return (Vec::new(), 0);
        }
        let has_live_streams = self.active_live_spec.is_some() || self.has_active_xyz_overlays();
        let has_polar = bundled_candidates.iter().any(|(_, is_polar)| *is_polar);
        let bundled_budget_bytes = if has_live_streams {
            (total_appetite_bytes / 4).max(if has_polar { default_tile_bytes } else { 0 })
        } else {
            total_appetite_bytes
        };
        let bundled_cap_tiles = bundled_budget_bytes / default_tile_bytes;

        bundled_candidates.sort_by(|(ka, pa), (kb, pb)| {
            pb.cmp(pa)
                .then_with(|| ka.coarsest_first_key().cmp(&kb.coarsest_first_key()))
        });

        let mut to_request = Vec::new();
        let mut admitted_count = 0usize;
        for (key, _) in bundled_candidates.into_iter().take(bundled_cap_tiles) {
            self.wanted_bundled.insert(key);
            admitted_count += 1;
            if !gpu_cache.contains(&key)
                && !pending_uploads.contains(&key)
                && !self.bundled_provider.is_in_flight(&key)
            {
                to_request.push(key);
            }
        }

        let bundled_total_bytes = admitted_count.saturating_mul(default_tile_bytes);
        (to_request, bundled_total_bytes)
    }

    fn admit_live_candidates(
        &mut self,
        mut live_candidates: Vec<(TileKey, f64)>,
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
        live_candidates.sort_by(|(ka, da), (kb, db)| {
            // Prioritize Pass-1 pinned z=0 root (`decode_rev == 0 && level == 0`),
            // then closest-to-camera (screen center), breaking ties coarsest-first.
            let ra = u8::from(!(ka.decode_rev == 0 && ka.level == 0));
            let rb = u8::from(!(kb.decode_rev == 0 && kb.level == 0));
            ra.cmp(&rb)
                .then_with(|| da.total_cmp(db))
                .then_with(|| ka.coarsest_first_key().cmp(&kb.coarsest_first_key()))
        });
        for (k, _) in live_candidates.into_iter().take(live_tile_cap) {
            self.wanted_live.insert(k);
        }
    }
}
