//! Visible planetary basemap tile candidate collection, VRAM appetite capping,
//! and bundled/live provider scheduling for [`BasemapManager`].

use std::collections::{HashMap, HashSet};

use veldmap_core::tile::{PlanetaryScheme, QuadTileId, TileKey};

use crate::gpu_tiles::{GpuTileCache, PendingUploads, display_tile_mip_bytes};

use super::bundled::{BUNDLED_MAX_LEVEL, BUNDLED_POLAR_MAX_LEVEL, BUNDLED_TILE_PX};
use super::manager::BasemapManager;

#[derive(Default)]
struct ScheduledCandidates {
    bundled_candidates: Vec<(TileKey, bool)>,
    live_candidates: Vec<(TileKey, f64)>,
}

impl BasemapManager {
    pub(super) fn bundled_tile_byte_size() -> usize {
        display_tile_mip_bytes(BUNDLED_TILE_PX)
    }
    /// Schedule missing visible tiles (identified purely by their planetary
    /// `QuadTileId`s, keeping `basemap` decoupled from `render::DrawSnapshot`)
    /// for both the bundled offline provider and the active live HTTP pipeline
    /// within the caller-provided VRAM `appetite_bytes` ceiling.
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
            gpu_cache,
            pending_uploads,
            appetite_bytes,
        );
    }

    /// Schedule missing visible tiles prioritized by squared ECEF distance from
    /// the camera eye (closest / screen-center tiles admitted before distant
    /// horizon tiles whenever VRAM appetite is constrained).
    pub(crate) fn schedule_for_prioritized_tiles(
        &mut self,
        visible_tiles: impl IntoIterator<Item = (QuadTileId, f64)>,
        gpu_cache: &GpuTileCache,
        pending_uploads: &PendingUploads,
        appetite_bytes: usize,
    ) {
        self.wanted_bundled.clear();
        self.wanted_live.clear();

        if !self.is_textured() {
            self.reconcile_providers(gpu_cache, pending_uploads);
            return;
        }

        let candidates = self.collect_tile_candidates(visible_tiles, gpu_cache);
        let default_tile_bytes = Self::bundled_tile_byte_size();

        let (bundled_to_request, bundled_total_bytes) = self.plan_bundled_requests(
            candidates.bundled_candidates,
            gpu_cache,
            pending_uploads,
            default_tile_bytes,
            appetite_bytes,
        );

        if self.active_live_spec.is_some() {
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
                        // No live carrier yet: request the single z=0 live root
                        // plus an offline bundled fallback while streaming.
                        if clamped_live.level > 0 {
                            let (root_id, _) = clamped_live.clamp_to_level(0);
                            record_live_key(policy.primary_key(root_id), 0.0);
                        }
                        let (fb_id, _) = tex_id.clamp_to_level(BUNDLED_MAX_LEVEL.min(2));
                        if let Some(fb_key) = policy.fallback_key(fb_id) {
                            record_bundled_candidate(fb_key, false);
                        }
                    }
                    // Keep requesting a coarse z=2 progressive live carrier
                    // until at least a z>=2 live ancestor is cached (so z=0
                    // uploading never cancels z=2 mid-flight).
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
        // Under a live basemap, reserve at least 75% of basemap VRAM appetite
        // for live tiles so bundled fallbacks can never deadlock live streaming
        // under tight budgets; prioritize primary PolarCap tiles ahead of
        // temporary non-polar fallbacks.
        let has_polar = bundled_candidates.iter().any(|(_, is_polar)| *is_polar);
        let bundled_budget_bytes = if self.active_live_spec.is_some() {
            (total_appetite_bytes / 4).max(if has_polar { default_tile_bytes } else { 0 })
        } else {
            total_appetite_bytes
        };
        let bundled_cap_tiles = bundled_budget_bytes / default_tile_bytes;

        bundled_candidates.sort_by(|(ka, pa), (kb, pb)| {
            // Primary PolarCap tiles first, then coarsest-first.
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
        let live_tile_bytes = default_tile_bytes.max(self.observed_live_tile_bytes);
        let live_tile_cap = live_appetite_bytes / live_tile_bytes;
        // Sort ALL visible live tiles (cached, queued, or uncached) together:
        // pinned z=0 root first, then closest-to-camera (screen center) before
        // distant horizon tiles, breaking ties coarsest-first. Sorting cached
        // and uncached together ensures cached horizon tiles from prior frames
        // never starve newly exposed screen-center tiles under tight caps.
        live_candidates.sort_by(|(ka, da), (kb, db)| {
            let ra = u8::from(ka.level > 0);
            let rb = u8::from(kb.level > 0);
            ra.cmp(&rb)
                .then_with(|| da.total_cmp(db))
                .then_with(|| ka.coarsest_first_key().cmp(&kb.coarsest_first_key()))
        });
        for (k, _) in live_candidates.into_iter().take(live_tile_cap) {
            self.wanted_live.insert(k);
        }
    }
}
