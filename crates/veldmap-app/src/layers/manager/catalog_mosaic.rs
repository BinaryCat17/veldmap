//! Live catalog-backed Sentinel-2 L2A mosaic (`CatalogTemporalMosaic`) open,
//! edit dispatch, `SceneClock` sync, debounced Tier-1/Tier-2/COG synchronization,
//! and asynchronous completion handling on [`OverlayManager`].

use std::sync::Arc;
use std::time::{Duration, Instant};

use veldmap_core::clock::{SceneClock, current_unix_secs};
use veldmap_net::CatalogProvider;

use super::super::LayerId;
use super::super::asset::LayerOrigin;
use super::super::layer::{LayerKind, SingleRasterPartsInput, build_single_raster_parts};
use super::super::mosaic::{
    CatalogMosaicEdit, CatalogMosaicOpenRequest, CatalogMosaicPendingWork, HydrateMissDisposition,
};
use super::super::remote_opener::{
    CatalogDiscoverPayload, CatalogHydratePayload, CatalogSceneOpenPayload, OpenSlotError,
    OpenedSceneData,
};
use super::super::scene_content::SceneContent;
use super::super::stack::OverlayLayer;
use super::{BandMathEdit, OverlayManager, OverlayMutation, alloc_seq};

impl OverlayManager {
    /// Register (or replace) the default [`CatalogProvider`] (`"sentinel-2-l2a"`)
    /// consumed by `CatalogTemporalMosaic` layers (zero `layers -> stac`
    /// coupling).
    #[cfg(test)]
    pub(crate) fn set_catalog_provider(&mut self, provider: Arc<dyn CatalogProvider>) {
        self.register_catalog_provider(super::super::DEFAULT_CATALOG_PROVIDER_ID, provider);
    }

    /// Register (or replace) a [`CatalogProvider`] under explicit sensor profile
    /// identifier `id` (e.g. `"sentinel-2-l2a"`, `"landsat-c2-l2"`).
    pub(crate) fn register_catalog_provider(
        &mut self,
        id: impl Into<String>,
        provider: Arc<dyn CatalogProvider>,
    ) {
        self.runtime.register_catalog_provider(id, provider);
    }

    /// Create and insert a live Sentinel-2 L2A `CatalogTemporalMosaic` layer
    /// immediately (`pin_root = false`, band-scaled logical pyramid VRAM
    /// appetite, zero auto-`BandStats` scans).
    pub(crate) fn open_catalog_mosaic(
        &mut self,
        request: CatalogMosaicOpenRequest,
        clock: SceneClock,
    ) -> Result<(LayerId, OverlayMutation), String> {
        let id = LayerId(alloc_seq(&mut self.next_layer_id));
        let layer = OverlayLayer::from_catalog_mosaic(id, request, clock);
        let mut mutation = OverlayMutation::default();
        let _ = self.insert_opened_layer(layer, &mut mutation);
        self.runtime.request_reschedule();
        Ok((id, mutation))
    }

    /// Synchronize all live `CatalogTemporalMosaic` layers with `clock`.
    pub(crate) fn sync_mosaics_to_scene_clock(&mut self, clock: SceneClock) -> bool {
        let mut changed = false;
        let mut affected = Vec::new();
        for layer in self.stack.layers_mut() {
            if let LayerKind::CatalogMosaic(cm) = layer.kind_mut()
                && cm.sync_scene_clock(clock)
            {
                changed = true;
                affected.push(layer.id());
            }
        }
        if changed {
            self.bump_overlay_rev();
            for id in affected {
                self.sync_catalog_mosaic(id, true);
            }
            self.runtime.request_reschedule();
        }
        changed
    }

    /// Update the active Timeline browse window on all live
    /// `CatalogTemporalMosaic` layers for Priority-2 background tick
    /// enrichment.
    pub(crate) fn sync_mosaics_browse_window(
        &mut self,
        window: Option<(veldmap_core::clock::UtcDate, veldmap_core::clock::UtcDate)>,
    ) -> bool {
        let mut affected = Vec::new();
        for layer in self.stack.layers_mut() {
            if let LayerKind::CatalogMosaic(cm) = layer.kind_mut()
                && cm.set_browse_window(window)
            {
                affected.push(layer.id());
            }
        }
        if affected.is_empty() {
            return false;
        }
        for id in affected {
            self.sync_catalog_mosaic(id, true);
        }
        self.runtime.request_reschedule();
        true
    }

    /// Shortest remaining pan/zoom settle debounce delay across active
    /// `CatalogTemporalMosaic` layers, or `None` when settled / idle.
    pub(crate) fn mosaic_settle_delay(&self) -> Option<Duration> {
        let now = Instant::now();
        self.stack
            .layers()
            .iter()
            .filter(|l| l.is_active())
            .filter_map(|l| match l.kind() {
                LayerKind::CatalogMosaic(cm) => cm.settle_remaining_delay(now),
                _ => None,
            })
            .min()
    }

    /// Consume any elapsed pan/zoom settle window across active
    /// `CatalogTemporalMosaic` layers so `SceneState` marks dirty once the
    /// 300 ms debounce finishes and runs post-settle discovery/opens.
    pub(super) fn take_mosaic_elapsed_settle(&mut self) -> bool {
        let now = Instant::now();
        let mut any = false;
        for layer in self.stack.layers_mut() {
            if layer.is_active()
                && let LayerKind::CatalogMosaic(cm) = layer.kind_mut()
            {
                any |= cm.take_elapsed_settle(now);
            }
        }
        any
    }

    pub(super) fn edit_catalog_mosaic_layer(
        &mut self,
        id: LayerId,
        edit: CatalogMosaicEdit,
    ) -> OverlayMutation {
        let is_topology_edit = matches!(
            edit,
            CatalogMosaicEdit::SetLens(_)
                | CatalogMosaicEdit::SetCompareMode(_)
                | CatalogMosaicEdit::BandMath(BandMathEdit::SetQaMaskEnabled(_))
        );
        let clears_inspect = matches!(
            edit,
            CatalogMosaicEdit::SetLens(_)
                | CatalogMosaicEdit::SetMaxCloudCover(_)
                | CatalogMosaicEdit::SetCompareMode(_)
                | CatalogMosaicEdit::BandMath(
                    BandMathEdit::SetQaMaskEnabled(_)
                        | BandMathEdit::SetQaMaskBits(_)
                        | BandMathEdit::SetQaDilationPx(_)
                )
        );
        let (changed, disabled_qa) = self.stack.get_mut(id).map_or((false, Vec::new()), |layer| {
            layer.apply_catalog_mosaic_edit(edit)
        });
        for sk in disabled_qa {
            self.cancel_stream_if_unused(sk);
        }
        let topology_changed = changed && is_topology_edit;
        if changed {
            if clears_inspect {
                self.click_inspect.clear();
            }
            self.bump_overlay_rev();
            self.sync_catalog_mosaic(id, true);
            self.runtime.request_reschedule();
        }
        OverlayMutation {
            changed,
            topology_changed,
            ..OverlayMutation::default()
        }
    }

    /// Reconcile in-flight Tier-1 discoveries, Tier-2 batch hydrations, remote
    /// COG / BandSet scene opens, and off-screen stream cancellations for `id`.
    pub(super) fn sync_catalog_mosaic(&mut self, id: LayerId, settled: bool) {
        let workspace_epoch = self.runtime.workspace_epoch();
        let workspace_cancel = self.workspace_cancel.clone();
        let is_offline = self.runtime.is_offline();
        let auto_stream_paused = self.runtime.is_auto_stream_paused();
        let allow_network = !is_offline && !auto_stream_paused;

        let mut pending = CatalogMosaicPendingWork::default();
        let mut deactivated_streams = Vec::new();
        let mut state_changed = false;

        if let Some(layer) = self.stack.get_mut(id) {
            if !layer.is_visible() {
                layer.cancel_async_loading();
                self.bump_overlay_rev();
                return;
            }
            if let LayerKind::CatalogMosaic(cm) = layer.kind_mut() {
                let prev_snapshot = cm.frame_snapshot_with_network(is_offline, auto_stream_paused);
                deactivated_streams = cm.take_deactivated_streams();
                // Even under `--offline` (`net = None`), runtime Offline Mode,
                // or `Pause / Metered`, run with `allow_network = false` so
                // warm `catalog_pages`, `stac_items`, `cog_headers`, and
                // `tiles.sqlite3` caches still discover, hydrate, open, and render.
                pending = cm.take_pending_work(settled, allow_network, &workspace_cancel, || {
                    alloc_seq(&mut self.next_async_open_seq)
                });
                state_changed =
                    prev_snapshot != cm.frame_snapshot_with_network(is_offline, auto_stream_paused);
            }
        }

        if state_changed
            || !deactivated_streams.is_empty()
            || !pending.discovers.is_empty()
            || !pending.hydrates.is_empty()
            || !pending.scene_opens.is_empty()
        {
            self.bump_overlay_rev();
        }

        for sk in deactivated_streams {
            self.cancel_stream_if_unused(sk);
        }

        for disc in pending.discovers {
            let mgrs_tile = disc.mgrs_tile.clone();
            let month = disc.month;
            if let Err(err) =
                self.remote_opener
                    .begin_catalog_discover(&self.runtime, workspace_epoch, id, disc)
                && let Some(layer) = self.stack.get_mut(id)
                && let LayerKind::CatalogMosaic(cm) = layer.kind_mut()
            {
                let _ = cm.on_discover_complete(mgrs_tile, month, Err(err));
                self.bump_overlay_rev();
            }
        }

        for hyd in pending.hydrates {
            let seq = hyd.seq;
            let requested = hyd.item_ids.clone();
            if let Err(err) =
                self.remote_opener
                    .begin_catalog_hydrate(&self.runtime, workspace_epoch, id, hyd)
                && let Some(layer) = self.stack.get_mut(id)
                && let LayerKind::CatalogMosaic(cm) = layer.kind_mut()
            {
                let _ = cm.on_hydrate_complete(seq, &requested, Err(err));
                self.bump_overlay_rev();
            }
        }

        for open in pending.scene_opens {
            let slot_key = open.slot_key.clone();
            let open_seq = open.open_seq;
            let provenance = open.provenance.clone();
            if let Err(err) = self.remote_opener.begin_open_catalog_scene(
                &self.runtime,
                workspace_epoch,
                id,
                open,
            ) && let Some(layer) = self.stack.get_mut(id)
                && let LayerKind::CatalogMosaic(cm) = layer.kind_mut()
            {
                let _ = cm.on_scene_open_complete(
                    slot_key,
                    open_seq,
                    provenance,
                    Err(OpenSlotError::Failed(err)),
                );
                self.bump_overlay_rev();
            }
        }
    }

    pub(super) fn handle_catalog_discover_result(
        &mut self,
        payload: CatalogDiscoverPayload,
        mutation: &mut OverlayMutation,
    ) {
        let CatalogDiscoverPayload {
            layer_id,
            mgrs_tile,
            month,
            revalidate,
            outcome,
            ..
        } = payload;
        let is_cancelled = matches!(&outcome, Err(err) if err.is_cancelled());
        let is_offline = matches!(&outcome, Err(veldmap_net::StacError::Offline));
        let auto_streaming_halted = self.runtime.is_auto_streaming_halted();
        let mapped = outcome.map_err(|e| e.to_string());
        let changed = self.stack.get_mut(layer_id).is_some_and(|layer| {
            let LayerKind::CatalogMosaic(cm) = layer.kind_mut() else {
                return false;
            };
            if is_cancelled {
                cm.on_discover_aborted(&mgrs_tile, month);
                false
            } else if is_offline {
                if auto_streaming_halted {
                    // Record offline/paused cache miss so we don't spin
                    // re-querying SQLite every frame; cleared automatically on
                    // resume / return to Online Mode.
                    cm.on_discover_offline_miss(&mgrs_tile, month);
                    false
                } else {
                    // Linearize against rapid Pause -> Unpause or
                    // Online -> Offline -> Online toggles: if auto-streaming is
                    // already active again, drop in-flight without poisoning
                    // `offline_missed_discover_pages` and re-sync immediately.
                    cm.on_discover_aborted(&mgrs_tile, month);
                    true
                }
            } else {
                cm.on_discover_complete_with_revalidate(
                    mgrs_tile,
                    month,
                    revalidate,
                    mapped,
                    Instant::now(),
                    current_unix_secs(),
                )
            }
        });
        if changed {
            self.bump_overlay_rev();
            mutation.changed = true;
            if !self.runtime.is_submit_backoff_active() {
                self.sync_catalog_mosaic(layer_id, true);
            }
            self.runtime.request_reschedule();
        }
    }

    pub(super) fn handle_catalog_hydrate_result(
        &mut self,
        payload: CatalogHydratePayload,
        mutation: &mut OverlayMutation,
    ) {
        let CatalogHydratePayload {
            layer_id,
            seq,
            requested_ids,
            allow_network,
            outcome,
            ..
        } = payload;
        let is_cancelled = matches!(&outcome, Err(err) if err.is_cancelled());
        let is_offline = matches!(&outcome, Err(veldmap_net::StacError::Offline));
        let auto_streaming_halted = self.runtime.is_auto_streaming_halted();
        let miss_disposition = if auto_streaming_halted {
            HydrateMissDisposition::MarkOfflineMissed
        } else if !allow_network {
            HydrateMissDisposition::RetryOnline
        } else {
            HydrateMissDisposition::MarkFailed
        };
        let mapped = outcome.map_err(|e| e.to_string());
        let changed = self.stack.get_mut(layer_id).is_some_and(|layer| {
            let LayerKind::CatalogMosaic(cm) = layer.kind_mut() else {
                return false;
            };
            if is_cancelled {
                cm.on_hydrate_aborted(seq, &requested_ids);
                false
            } else if is_offline {
                if auto_streaming_halted {
                    cm.on_hydrate_offline_miss(seq, &requested_ids);
                    false
                } else {
                    cm.on_hydrate_aborted(seq, &requested_ids);
                    true
                }
            } else {
                cm.on_hydrate_complete_with_policy(seq, &requested_ids, mapped, miss_disposition)
            }
        });
        if changed {
            self.bump_overlay_rev();
            mutation.changed = true;
            if !self.runtime.is_submit_backoff_active() {
                self.sync_catalog_mosaic(layer_id, true);
            }
            self.runtime.request_reschedule();
        }
    }

    pub(super) fn handle_catalog_scene_open_result(
        &mut self,
        payload: CatalogSceneOpenPayload,
        mutation: &mut OverlayMutation,
    ) {
        let CatalogSceneOpenPayload {
            layer_id,
            slot_key,
            open_seq,
            provenance,
            outcome,
            ..
        } = payload;

        let is_offline = matches!(&outcome, Err(OpenSlotError::Offline));
        let is_deferred = matches!(&outcome, Err(OpenSlotError::Busy | OpenSlotError::Offline));
        let auto_streaming_halted = self.runtime.is_auto_streaming_halted();
        let content_res = match outcome {
            Ok(OpenedSceneData::RemoteSingle {
                meta,
                prefetcher,
                source,
                frame,
            }) => {
                let relaid = alloc_seq(&mut self.next_relaid);
                let origin = LayerOrigin::remote(meta, prefetcher, Arc::clone(&source));
                let (asset, _style) = build_single_raster_parts(SingleRasterPartsInput {
                    name: provenance.scene_id.clone(),
                    origin,
                    source,
                    frame,
                    crs_override: None,
                    style: None,
                    relaid,
                });
                Ok(SceneContent::Single(Box::new(asset)))
            }
            Ok(OpenedSceneData::BandMath { bands, qa }) => {
                let ctx_label = format!("mosaic {layer_id:?} scene {}", slot_key.item_id);
                match self.build_band_math_assets(bands, qa, &ctx_label) {
                    Ok((band_assets, qa_asset)) => Ok(SceneContent::BandSet {
                        bands: band_assets,
                        qa: qa_asset.map(Box::new),
                    }),
                    Err(err) => Err(OpenSlotError::Failed(err)),
                }
            }
            Ok(OpenedSceneData::LocalSingle { .. }) => Err(OpenSlotError::Failed(
                "unexpected local single result for catalog mosaic scene".to_owned(),
            )),
            Err(err) => Err(err),
        };

        let result = self.stack.get_mut(layer_id).and_then(|layer| {
            let LayerKind::CatalogMosaic(cm) = layer.kind_mut() else {
                return None;
            };
            if is_offline && auto_streaming_halted {
                Some((
                    cm.on_scene_open_offline_miss(slot_key, open_seq),
                    Vec::new(),
                ))
            } else {
                Some(cm.on_scene_open_complete(slot_key, open_seq, provenance, content_res))
            }
        });

        let Some((changed, evicted)) = result else {
            return;
        };
        if !changed {
            return;
        }

        self.bump_overlay_rev();
        for slot in evicted {
            let mut evicted_streams = Vec::new();
            slot.content
                .for_each_asset(|a| evicted_streams.push(a.meta().stream_key()));
            for sk in evicted_streams {
                self.cancel_stream_if_unused(sk);
            }
        }
        if !is_deferred {
            mutation.changed = true;
            mutation.topology_changed = true;
            if !self.runtime.is_submit_backoff_active() {
                self.sync_catalog_mosaic(layer_id, true);
            }
            self.runtime.request_reschedule();
        } else if is_offline && !auto_streaming_halted {
            if !self.runtime.is_submit_backoff_active() {
                self.sync_catalog_mosaic(layer_id, true);
            }
            self.runtime.request_reschedule();
        }
    }

    /// Test helper: open local GeoTIFF band files (+ optional `SCL` file) and
    /// insert them directly as a ready scene in `CatalogTemporalMosaic` (in
    /// back-to-front painter's order) for deterministic offline verification of
    /// cursor provenance, intra-layer swipe probing, analytics, and GeoTIFF export.
    #[cfg(test)]
    pub(crate) fn seed_test_catalog_mosaic_bandset_scene(
        &mut self,
        layer_id: LayerId,
        epoch_a: bool,
        provenance: super::super::mosaic::SceneProvenance,
        band_paths: &[(&str, &std::path::Path)],
        scl_path: Option<&std::path::Path>,
    ) {
        use super::super::mosaic::{CatalogSceneSlotKey, CatalogStreamKind};
        use super::super::opener::open_local_raster;
        use super::super::remote_opener::{OpenedBandAsset, OpenedBandAssetOrigin};

        let cancel = veldmap_core::sync::CancelToken::new();
        let open_one = |label: &str, path: &std::path::Path| -> OpenedBandAsset {
            let (source, frame) = open_local_raster(
                path,
                &self.runtime.fingerprint_cache,
                &self.runtime.budget,
                false,
                None,
                &cancel,
            )
            .expect("open test band geotiff");
            OpenedBandAsset {
                label: label.to_owned(),
                origin: OpenedBandAssetOrigin::Local {
                    path: path.to_path_buf(),
                    crs_override: None,
                },
                source,
                frame,
                band: veldmap_core::tile::BandKey::Index(0),
            }
        };
        let bands: Vec<OpenedBandAsset> =
            band_paths.iter().map(|(lbl, p)| open_one(lbl, p)).collect();
        let scl = scl_path.map(|p| open_one("SCL", p));
        let (band_assets, scl_asset) = self
            .build_band_math_assets(bands, scl, &provenance.scene_id)
            .expect("build test band_math assets");
        let content = SceneContent::BandSet {
            bands: band_assets,
            qa: scl_asset.map(Box::new),
        };
        let layer = self.stack.get_mut(layer_id).expect("catalog mosaic layer");
        let LayerKind::CatalogMosaic(cm) = layer.kind_mut() else {
            panic!("expected CatalogMosaic");
        };
        let stream_kind = CatalogStreamKind::BandMath(cm.lens().physical_recipe_id().to_owned());
        let key = CatalogSceneSlotKey {
            item_id: provenance.scene_id.clone(),
            stream_kind,
        };
        cm.insert_test_ready_scene(epoch_a, key, content, provenance);
        self.bump_overlay_rev();
    }
}
