//! Global virtual DEM mosaic (`DemMosaicLayer`) open, edit dispatch, visible
//! geocell synchronization, and asynchronous geocell completion handling for
//! [`OverlayManager`].

use std::sync::Arc;

use veldmap_core::tile::BandKey;
use veldmap_raster::relief_stream_spec_for_band;

use super::super::LayerId;
use super::super::asset::{GeoBinding, LayerOrigin, RasterAsset};
use super::super::dem_mosaic::{
    DemMosaicGeocellComplete, DemMosaicOpenRequest, PendingGeocellLoad,
};
use super::super::layer::LayerKind;
use super::super::remote_opener::{DemMosaicGeocellOpenPayload, DemMosaicGeocellOutcome};
use super::super::stack::OverlayLayer;
use super::{DemMosaicEdit, OverlayManager, OverlayMutation, alloc_seq};

impl OverlayManager {
    /// Create and insert a global `LayerKind::DemMosaic` layer immediately
    /// (`pin_root = false`, single-logical-pyramid VRAM appetite). Visible
    /// `1°×1°` geocells stream on demand on the next frame pass.
    pub(crate) fn open_dem_mosaic(
        &mut self,
        request: DemMosaicOpenRequest,
    ) -> Result<(LayerId, OverlayMutation), String> {
        let id = LayerId(alloc_seq(&mut self.next_layer_id));
        let layer = OverlayLayer::from_dem_mosaic(id, request);
        let mut mutation = OverlayMutation::default();
        let _ = self.insert_opened_layer(layer, &mut mutation);
        self.runtime.request_reschedule();
        Ok((id, mutation))
    }

    /// Return the active Terrain Drape modifier layer ID, if one is loaded.
    #[cfg(test)]
    pub(crate) fn terrain_drape_layer_id(&self) -> Option<LayerId> {
        self.stack
            .layers()
            .iter()
            .rev()
            .find(|layer| layer.is_terrain_drape())
            .map(OverlayLayer::id)
    }

    /// Toggle the independent Terrain Drape modifier on or off (reusing an
    /// existing Terrain Drape `DemMosaic` layer by toggling visibility, or
    /// lazily opening zero-auth COP-DEM GLO-30 `Hillshade Multiply` when
    /// enabled for the first time).
    #[cfg(test)]
    pub(crate) fn set_terrain_drape_enabled(
        &mut self,
        enabled: bool,
    ) -> (Option<LayerId>, OverlayMutation) {
        if let Some(id) = self.terrain_drape_layer_id() {
            let mutation = self.set_visible(id, enabled);
            return (Some(id), mutation);
        }
        if !enabled {
            return (None, OverlayMutation::default());
        }
        let mut req = DemMosaicOpenRequest::cop_dem_glo30();
        req.opacity = 0.55;
        match self.open_dem_mosaic(req) {
            Ok((id, mutation)) => (Some(id), mutation),
            Err(_) => (None, OverlayMutation::default()),
        }
    }

    /// Apply a [`super::ReliefEdit`] to the active Terrain Drape modifier layer
    /// (creating it on demand if not yet present).
    #[cfg(test)]
    pub(crate) fn edit_terrain_drape(
        &mut self,
        edit: super::ReliefEdit,
    ) -> (Option<LayerId>, OverlayMutation) {
        let id = match self.terrain_drape_layer_id() {
            Some(existing) => existing,
            None => match self.set_terrain_drape_enabled(true) {
                (Some(created), mut open_mut) => {
                    let edit_mut = self.edit_dem_mosaic_layer(created, DemMosaicEdit::Relief(edit));
                    open_mut.changed |= edit_mut.changed;
                    return (Some(created), open_mut);
                }
                (None, mut_) => return (None, mut_),
            },
        };
        let mutation = self.edit_dem_mosaic_layer(id, DemMosaicEdit::Relief(edit));
        (Some(id), mutation)
    }

    pub(super) fn edit_dem_mosaic_layer(
        &mut self,
        id: LayerId,
        edit: DemMosaicEdit,
    ) -> OverlayMutation {
        let changed = self
            .stack
            .get_mut(id)
            .is_some_and(|layer| layer.apply_dem_mosaic_edit(edit));
        if changed {
            self.bump_overlay_rev();
            if matches!(edit, DemMosaicEdit::RetryFailed) {
                self.sync_dem_mosaic_geocells(id);
                self.runtime.request_reschedule();
            }
        }
        OverlayMutation {
            changed,
            ..OverlayMutation::default()
        }
    }

    /// Reconcile in-flight and pending `1°×1°` geocell opens and off-screen
    /// open-geocell stream cancellations for `id` against its current visible
    /// geocell set.
    pub(super) fn sync_dem_mosaic_geocells(&mut self, id: LayerId) {
        let mut to_spawn: Vec<PendingGeocellLoad> = Vec::new();
        let mut deactivated_streams = Vec::new();
        let workspace_epoch = self.runtime.workspace_epoch();
        let workspace_cancel = self.workspace_cancel.clone();

        let has_net = self.runtime.net().is_some();
        let halted = self.runtime.is_auto_streaming_halted();
        let allow_network = has_net && !halted;
        let mut state_changed = false;
        if let Some(layer) = self.stack.get_mut(id) {
            if !layer.is_visible() {
                layer.cancel_async_loading();
                self.bump_overlay_rev();
                return;
            }
            match layer.kind_mut() {
                LayerKind::DemMosaic(dm) => {
                    let prev_snapshot = dm.sync_snapshot();
                    deactivated_streams = dm.take_deactivated_streams();
                    // Even under `--offline` (`net = None`), runtime Offline
                    // Mode, or `Pause / Metered`, run with `allow_network = false`
                    // so warm `cog_headers` and `tiles.sqlite3` caches still
                    // open and render with zero HTTP.
                    to_spawn = dm.take_geocells_to_load(allow_network, &workspace_cancel, || {
                        alloc_seq(&mut self.next_async_open_seq)
                    });
                    state_changed = prev_snapshot != dm.sync_snapshot();
                }
                LayerKind::BandMath(bm) => {
                    for band in &mut bm.bands {
                        if let Some(dm) = band.as_dem_mosaic_mut() {
                            let prev_snapshot = dm.sync_snapshot();
                            deactivated_streams.extend(dm.take_deactivated_streams());
                            to_spawn.extend(dm.take_geocells_to_load(
                                allow_network,
                                &workspace_cancel,
                                || alloc_seq(&mut self.next_async_open_seq),
                            ));
                            if prev_snapshot != dm.sync_snapshot() {
                                state_changed = true;
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        if state_changed || !to_spawn.is_empty() || !deactivated_streams.is_empty() {
            self.bump_overlay_rev();
        }

        for sk in deactivated_streams {
            self.cancel_stream_if_unused(sk);
        }

        for load in to_spawn {
            let coord = load.coord;
            let open_seq = load.open_seq;
            if let Err(err) = self.remote_opener.begin_open_dem_mosaic_geocell(
                &self.runtime,
                workspace_epoch,
                id,
                load,
            ) && let Some(layer) = self.stack.get_mut(id)
            {
                let mut failed = false;
                match layer.kind_mut() {
                    LayerKind::DemMosaic(dm) => {
                        failed = dm
                            .complete_geocell_open(
                                coord,
                                open_seq,
                                DemMosaicGeocellComplete::Failed(err),
                            )
                            .is_some();
                    }
                    LayerKind::BandMath(bm) => {
                        for band in &mut bm.bands {
                            if let Some(dm) = band.as_dem_mosaic_mut()
                                && dm.has_loading_seq(coord, open_seq)
                            {
                                failed = dm
                                    .complete_geocell_open(
                                        coord,
                                        open_seq,
                                        DemMosaicGeocellComplete::Failed(err),
                                    )
                                    .is_some();
                                break;
                            }
                        }
                    }
                    _ => {}
                }
                if failed {
                    self.bump_overlay_rev();
                }
            }
        }
    }

    pub(super) fn handle_dem_mosaic_geocell_result(
        &mut self,
        payload: DemMosaicGeocellOpenPayload,
        mutation: &mut OverlayMutation,
    ) {
        let DemMosaicGeocellOpenPayload {
            layer_id,
            coord,
            open_seq,
            outcome,
            ..
        } = payload;

        let still_expected = self
            .stack
            .get(layer_id)
            .is_some_and(|layer| match layer.kind() {
                LayerKind::DemMosaic(dm) => dm.has_loading_seq(coord, open_seq),
                LayerKind::BandMath(bm) => bm
                    .bands
                    .iter()
                    .filter_map(|b| b.as_dem_mosaic())
                    .any(|dm| dm.has_loading_seq(coord, open_seq)),
                _ => false,
            });
        if !still_expected {
            return;
        }

        let is_offline = matches!(outcome, DemMosaicGeocellOutcome::Offline);
        let is_busy = matches!(outcome, DemMosaicGeocellOutcome::Busy);
        let is_deferred = is_offline || is_busy;
        let auto_streaming_halted = self.runtime.is_auto_streaming_halted();
        let complete = match outcome {
            DemMosaicGeocellOutcome::Opened(opened) => {
                let relaid = alloc_seq(&mut self.next_relaid);
                let relief_spec = relief_stream_spec_for_band(BandKey::Index(0));
                match opened.source.pyramid_meta(relief_spec) {
                    Ok(pyramid_meta) => {
                        let desc = opened.source.description();
                        let geo = GeoBinding::new(
                            opened.frame,
                            desc.width,
                            desc.height,
                            pyramid_meta.max_level(),
                            None,
                            relaid,
                        );
                        let origin = LayerOrigin::remote(
                            opened.meta,
                            opened.prefetcher,
                            Arc::clone(&opened.source),
                        );
                        let asset = RasterAsset::new(
                            coord.short_label(),
                            origin,
                            opened.source,
                            geo,
                            pyramid_meta,
                        );
                        DemMosaicGeocellComplete::Opened(Box::new(asset))
                    }
                    Err(err) => DemMosaicGeocellComplete::Failed(err.to_string()),
                }
            }
            DemMosaicGeocellOutcome::NotFound => DemMosaicGeocellComplete::NotFound,
            DemMosaicGeocellOutcome::Offline => {
                if auto_streaming_halted {
                    DemMosaicGeocellComplete::Offline
                } else {
                    // Linearize against rapid Offline/Pause -> Online toggles:
                    // auto-streaming is already active again, so reset to
                    // `Unloaded` without poisoning `offline_missed` and re-sync.
                    DemMosaicGeocellComplete::Busy
                }
            }
            DemMosaicGeocellOutcome::Busy => DemMosaicGeocellComplete::Busy,
            DemMosaicGeocellOutcome::Failed(err) => DemMosaicGeocellComplete::Failed(err),
        };

        let completed = self
            .stack
            .get_mut(layer_id)
            .and_then(|layer| match layer.kind_mut() {
                LayerKind::DemMosaic(dm) => dm.complete_geocell_open(coord, open_seq, complete),
                LayerKind::BandMath(bm) => {
                    let dm = bm
                        .bands
                        .iter_mut()
                        .filter_map(|b| b.as_dem_mosaic_mut())
                        .find(|dm| dm.has_loading_seq(coord, open_seq))?;
                    dm.complete_geocell_open(coord, open_seq, complete)
                }
                _ => None,
            });
        let Some(completed) = completed else {
            return;
        };

        self.bump_overlay_rev();
        for sk in completed.evicted_streams {
            self.cancel_stream_if_unused(sk);
        }
        if !is_deferred {
            mutation.changed = true;
            mutation.topology_changed = true;
            if !self.runtime.is_submit_backoff_active() {
                self.sync_dem_mosaic_geocells(layer_id);
            }
            self.runtime.request_reschedule();
        } else if is_offline {
            // Either `coord` was just recorded in `offline_missed` (freeing an
            // in-flight slot to probe remaining visible geocells from
            // `cog_headers`) or auto-streaming resumed while the cache-only
            // open was in flight and should re-spawn online immediately.
            if !self.runtime.is_submit_backoff_active() {
                self.sync_dem_mosaic_geocells(layer_id);
            }
            self.runtime.request_reschedule();
        }
    }
}
