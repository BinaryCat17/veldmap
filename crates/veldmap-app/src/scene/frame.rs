//! Per-frame tile upload draining, cached [`DrawSnapshot`] building, provider
//! reconciliation, and repaint hints for [`SceneState`].

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use veldmap_core::geo::Camera;
use veldmap_core::tile::TileKey;

use crate::gpu_tiles::{
    DEFAULT_UPLOAD_BYTE_BUDGET, DEFAULT_UPLOAD_TIME_BUDGET, UploadBatchReport, UploadPassParams,
    WantedTileSet,
};
use crate::layers::OverlayFrameCtx;
use crate::render::{DrawSnapshot, SnapshotBuildParams, TileCarrierPolicy};

use super::SceneState;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SnapshotKey {
    eye_bits: [u64; 3],
    up_bits: [u64; 3],
    width_px: u32,
    height_px: u32,
    ppp_bits: u32,
    show_graticule: bool,
    show_stac_overlays: bool,
    scene_generation: u64,
}

impl SnapshotKey {
    fn new(
        camera: &Camera,
        viewport_px: [u32; 2],
        pixels_per_point: f32,
        show_graticule: bool,
        show_stac_overlays: bool,
        scene_generation: u64,
    ) -> Self {
        let eye = camera.eye_ecef();
        let (_, up, _) = camera.basis();
        Self {
            eye_bits: eye.to_array().map(f64::to_bits),
            up_bits: up.to_array().map(f64::to_bits),
            width_px: viewport_px[0],
            height_px: viewport_px[1],
            ppp_bits: pixels_per_point.to_bits(),
            show_graticule,
            show_stac_overlays,
            scene_generation,
        }
    }
}

/// Repaint scheduling hint returned by [`SceneState::end_frame`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SceneRepaintHint {
    /// No scene-driven repaint needed.
    None,
    /// Schedule a delayed retry after an overlay decode lane saturation backoff.
    After(Duration),
    /// Request an immediate follow-up frame (budget-deferred uploads remain or
    /// partial upload progress may have unprotected a deferred tile).
    Immediate,
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct FrameState {
    reconciled: bool,
    uploaded: usize,
    remaining_ready: usize,
    deferred_protected: usize,
}

pub(super) struct CachedFrameSnapshot {
    key: SnapshotKey,
    snapshot: Arc<DrawSnapshot>,
    /// Exact GPU carrier tile keys referenced by `snapshot`'s basemap and
    /// overlay layers, retained outside [`DrawSnapshot`] for active-frame
    /// upload eviction protection.
    carrier_keys: HashSet<TileKey>,
    /// Whether `snapshot` contains any visible `PolarCap` tiles (used to avoid
    /// spurious `DrawSnapshot` rebuilds when off-screen polar rims flush).
    has_polar_tiles: bool,
}

impl SceneState {
    /// Purge stale harmonic polar-cap tile revisions from both GPU VRAM and
    /// pending uploads.
    pub(super) fn purge_stale_polar_caches(&mut self) {
        let basemap = &self.basemap;
        let is_stale_polar = |k: &TileKey| basemap.is_stale_polar_key(k);
        self.gpu_tile_cache.remove_where(is_stale_polar);
        self.pending_uploads.clear_where(is_stale_polar);
    }

    /// Reconcile background tile providers against current GPU + pending state.
    pub(super) fn reconcile_providers(&mut self) {
        self.basemap
            .reconcile_providers(&self.gpu_tile_cache, &self.pending_uploads);
        self.overlays
            .reconcile(&self.gpu_tile_cache, &self.pending_uploads);
        if let Some(frame) = &mut self.active_frame {
            frame.reconciled = true;
        }
    }

    /// Begin a UI frame by draining background tile completions into VRAM
    /// within the per-frame byte/time budget while protecting active-frame
    /// carriers. Call [`Self::end_frame`] once the frame's UI/viewport pass
    /// completes.
    pub(crate) fn begin_frame(&mut self, device: &wgpu::Device, queue: &wgpu::Queue) {
        let report = self.drain_tile_uploads(device, queue);
        self.active_frame = Some(FrameState {
            reconciled: false,
            uploaded: report.uploaded,
            remaining_ready: report.remaining_ready,
            deferred_protected: report.deferred_protected,
        });
    }

    /// Drain background tile completions and upload coarsest-first within the
    /// per-frame VRAM/time budget while protecting active-frame carriers.
    fn drain_tile_uploads(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
    ) -> UploadBatchReport {
        let mut wanted = self.basemap.wanted_tile_sets().to_vec();
        let mut overlay_wanted = Vec::new();
        self.overlays.extend_wanted_tile_sets(&mut overlay_wanted);
        wanted.extend(overlay_wanted.into_iter().map(WantedTileSet::Set));
        let protected = self
            .cached_snapshot
            .as_ref()
            .map(|cached| &cached.carrier_keys);
        let report = self.pending_uploads.drain_and_upload(
            device,
            queue,
            &mut self.gpu_tile_cache,
            UploadPassParams {
                wanted: &wanted,
                protected,
                byte_budget: DEFAULT_UPLOAD_BYTE_BUDGET,
                time_budget: DEFAULT_UPLOAD_TIME_BUDGET,
            },
        );
        self.basemap.record_upload_report(&report);
        self.overlays.record_upload_report(&report);
        let (polar_changed, evict_old_polar) = self.basemap.sync_polar_rim(&self.gpu_tile_cache);
        if evict_old_polar {
            self.purge_stale_polar_caches();
        }
        let polar_visible = self
            .cached_snapshot
            .as_ref()
            .is_some_and(|c| c.has_polar_tiles);
        if report.uploaded > 0
            || (polar_changed && polar_visible)
            || self.overlays.take_reschedule_needed()
        {
            self.mark_dirty();
        }
        report
    }

    /// Return the cached immutable `Arc<DrawSnapshot>` when `(camera, viewport,
    /// show_graticule, show_stac_overlays, scene_generation)` is unchanged
    /// (avoiding quadtree traversal on 120 Hz mouse hover), or rebuild and
    /// schedule missing tiles.
    pub(crate) fn snapshot_for_frame(
        &mut self,
        camera: Camera,
        width_px: u32,
        height_px: u32,
        pixels_per_point: f32,
        show_graticule: bool,
        show_stac_overlays: bool,
    ) -> Arc<DrawSnapshot> {
        self.update_viewport_target_vram(width_px, height_px);
        let key = SnapshotKey::new(
            &camera,
            [width_px, height_px],
            pixels_per_point,
            show_graticule,
            show_stac_overlays,
            self.scene_generation,
        );
        if let Some(cached) = &self.cached_snapshot
            && cached.key == key
        {
            return Arc::clone(&cached.snapshot);
        }

        let textured = self.basemap.is_textured();
        let quadtree_config = self.basemap.quadtree_config();
        let policy = self.basemap.carrier_policy();
        let carrier =
            textured.then_some((&policy as &dyn TileCarrierPolicy, &mut self.gpu_tile_cache));
        let (mut snapshot_inner, mut carrier_keys) = DrawSnapshot::build(
            SnapshotBuildParams {
                camera,
                width_px,
                height_px,
                pixels_per_point,
                show_graticule,
                config: &quadtree_config,
            },
            carrier,
        );

        let (xyz_overlay_draws, pass2_live_candidates) = self.basemap.build_xyz_overlay_draws(
            &camera,
            width_px,
            height_px,
            snapshot_inner.grid_cells,
            &mut self.gpu_tile_cache,
            &mut carrier_keys,
        );
        snapshot_inner.xyz_overlays = xyz_overlay_draws;

        let has_stream_tiles = self.basemap.has_any_active_tiles();
        let raw_basemap_weight = if has_stream_tiles {
            self.basemap.appetite_weight_bytes()
        } else {
            0
        };
        let overlay_weight = self
            .overlays
            .visible_appetite_weight_bytes(&camera, width_px, height_px);
        // Reserve at least 25% of the combined `< 75%` VRAM appetite ceiling for
        // planetary basemap + Pass-2 XYZ tile streams whenever overlays are on
        // screen (including when Pass-1 is `EllipsoidOnly` with active Pass-2
        // XYZ overlays) so multi-band overlay stacks never starve them.
        let basemap_weight = if has_stream_tiles {
            raw_basemap_weight.max(overlay_weight.div_ceil(3))
        } else {
            0
        };
        let total_weight = basemap_weight.saturating_add(overlay_weight).max(1);

        let overlay_layers = self.overlays.build_and_schedule(&mut OverlayFrameCtx {
            camera: &camera,
            width_px,
            height_px,
            gpu_cache: &mut self.gpu_tile_cache,
            pending: &self.pending_uploads,
            total_appetite_weight: total_weight,
            carrier_keys: &mut carrier_keys,
        });
        snapshot_inner.overlays = overlay_layers;
        let mut draw_vectors = self.vectors.draw_layers();
        if let Some(selected_hl) = self.vectors.selected_feature_draw_layer() {
            draw_vectors.push(selected_hl);
        }
        if show_stac_overlays {
            self.stac.push_draw_layers(&mut draw_vectors);
        }
        if let Some(analytics_hl) = self.analytics.draw_highlight_layer() {
            draw_vectors.push(analytics_hl.clone());
        }
        self.measure.push_draw_layers(&mut draw_vectors);
        if let Some(edit_overlay) = self.vector_edit.draw_overlay() {
            draw_vectors.push(edit_overlay);
        }
        snapshot_inner.vectors = draw_vectors;

        let snapshot = Arc::new(snapshot_inner);

        let basemap_appetite_bytes = self
            .gpu_tile_cache
            .proportional_pyramid_byte_cap(basemap_weight, total_weight);
        self.basemap.schedule_for_prioritized_tiles(
            snapshot.visible_tex_priorities(),
            pass2_live_candidates,
            &self.gpu_tile_cache,
            &self.pending_uploads,
            basemap_appetite_bytes,
        );

        let has_polar_tiles = snapshot.visible_tex_priorities().any(|(id, _)| {
            matches!(
                id.scheme,
                veldmap_core::tile::PlanetaryScheme::PolarCap { .. }
            )
        });
        self.cached_snapshot = Some(CachedFrameSnapshot {
            key,
            snapshot: Arc::clone(&snapshot),
            carrier_keys,
            has_polar_tiles,
        });
        if let Some(frame) = &mut self.active_frame {
            frame.reconciled = true;
        }
        snapshot
    }

    /// Finalize the active UI frame: reconcile background providers if uploads
    /// progressed or remained deferred without a snapshot rebuild (e.g. a
    /// collapsed window), and return the scene-driven [`SceneRepaintHint`].
    pub(crate) fn end_frame(&mut self) -> SceneRepaintHint {
        let frame = self.active_frame.take().unwrap_or_default();
        if !frame.reconciled
            && (frame.uploaded > 0 || frame.remaining_ready > 0 || frame.deferred_protected > 0)
        {
            self.reconcile_providers();
        }

        if frame.remaining_ready > 0 || (frame.uploaded > 0 && frame.deferred_protected > 0) {
            return SceneRepaintHint::Immediate;
        }
        let min_delay = match (
            self.overlays.retry_delay(),
            self.basemap.polar_rim_retry_delay(),
        ) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        match min_delay {
            Some(delay) if delay.is_zero() => SceneRepaintHint::Immediate,
            Some(delay) => SceneRepaintHint::After(delay),
            None => SceneRepaintHint::None,
        }
    }
}
