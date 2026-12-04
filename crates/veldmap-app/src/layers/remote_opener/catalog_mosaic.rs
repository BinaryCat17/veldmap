//! Non-blocking Tier-1 catalog discovery, Tier-2 batch item hydration, and
//! remote COG / BandSet scene opening dispatch for `CatalogTemporalMosaic` on
//! [`RemoteOpenTracker`].

use std::sync::Arc;

use veldmap_net::{CatalogCell, CatalogTickPage, StacError, StacItem, YearMonth};

use super::super::LayerId;
use super::super::mosaic::{
    CatalogSceneOpenSpec, CatalogSceneSlotKey, PendingCatalogDiscover, PendingCatalogHydrate,
    PendingCatalogSceneOpen, SceneProvenance,
};
use super::super::runtime::OverlayRuntime;
use super::band_set::{BandSetOpenSpec, validate_band_set_inputs};
use super::single::OpenSlotError;
use super::{OpenedSceneData, RemoteOpenResult, RemoteOpenTracker};

/// Completed Tier-1 catalog discovery page payload.
pub(in crate::layers) struct CatalogDiscoverPayload {
    pub(in crate::layers) epoch: u64,
    pub(in crate::layers) layer_id: LayerId,
    pub(in crate::layers) mgrs_tile: String,
    pub(in crate::layers) month: YearMonth,
    pub(in crate::layers) outcome: Result<Arc<CatalogTickPage>, StacError>,
}

/// Completed Tier-2 batched item hydration payload.
pub(in crate::layers) struct CatalogHydratePayload {
    pub(in crate::layers) epoch: u64,
    pub(in crate::layers) layer_id: LayerId,
    pub(in crate::layers) seq: u64,
    pub(in crate::layers) requested_ids: Vec<String>,
    pub(in crate::layers) outcome: Result<Vec<StacItem>, StacError>,
}

/// Completed remote COG / BandSet scene open payload for a
/// `CatalogTemporalMosaic` slot.
pub(in crate::layers) struct CatalogSceneOpenPayload {
    pub(in crate::layers) epoch: u64,
    pub(in crate::layers) layer_id: LayerId,
    pub(in crate::layers) slot_key: CatalogSceneSlotKey,
    pub(in crate::layers) open_seq: u64,
    pub(in crate::layers) provenance: SceneProvenance,
    pub(in crate::layers) outcome: Result<OpenedSceneData, OpenSlotError>,
}

fn missing_catalog_provider_error(sensor_profile_id: Option<&str>) -> String {
    match sensor_profile_id.map(str::trim).filter(|id| !id.is_empty()) {
        Some(id) => format!("No catalog provider is registered for sensor profile `{id}`"),
        None => "No catalog provider is configured".to_owned(),
    }
}

impl RemoteOpenTracker {
    /// Spawn a non-blocking Tier-1 catalog month-tick discovery onto
    /// `NetContext` (still serving warm `catalog.sqlite3` hits when runtime
    /// Offline Mode is enabled; returns `Err` when `NetContext` was never
    /// initialized in air-gap mode).
    pub(in crate::layers) fn begin_catalog_discover(
        &self,
        runtime: &Arc<OverlayRuntime>,
        workspace_epoch: u64,
        layer_id: LayerId,
        req: PendingCatalogDiscover,
    ) -> Result<(), String> {
        let Some(net) = runtime.net() else {
            return Err("Offline Mode is enabled".to_owned());
        };
        let Some(provider) = runtime.resolve_catalog_provider(req.sensor_profile_id.as_deref())
        else {
            return Err(missing_catalog_provider_error(
                req.sensor_profile_id.as_deref(),
            ));
        };
        let Some(cell) = CatalogCell::mgrs_tile(&req.mgrs_tile) else {
            return Err(format!("invalid MGRS tile `{}`", req.mgrs_tile));
        };
        let tx = self.tx.clone();
        let wakeup = Arc::clone(&runtime.wakeup);
        let mgrs_tile = req.mgrs_tile;
        let month = req.month;
        net.spawn_catalog_discover(
            provider,
            cell,
            month,
            req.allow_network,
            req.cancel,
            move |outcome| {
                let _ = tx.send(RemoteOpenResult::CatalogDiscover(CatalogDiscoverPayload {
                    epoch: workspace_epoch,
                    layer_id,
                    mgrs_tile,
                    month,
                    outcome,
                }));
                (wakeup)();
            },
        );
        Ok(())
    }

    /// Spawn a non-blocking Tier-2 batched item hydration onto `NetContext`.
    pub(in crate::layers) fn begin_catalog_hydrate(
        &self,
        runtime: &Arc<OverlayRuntime>,
        workspace_epoch: u64,
        layer_id: LayerId,
        req: PendingCatalogHydrate,
    ) -> Result<(), String> {
        let net = runtime.online_net()?;
        let Some(provider) = runtime.resolve_catalog_provider(req.sensor_profile_id.as_deref())
        else {
            return Err(missing_catalog_provider_error(
                req.sensor_profile_id.as_deref(),
            ));
        };
        let tx = self.tx.clone();
        let wakeup = Arc::clone(&runtime.wakeup);
        let seq = req.seq;
        let requested_ids = req.item_ids.clone();
        net.spawn_catalog_hydrate(provider, req.item_ids, req.cancel, move |outcome| {
            let _ = tx.send(RemoteOpenResult::CatalogHydrate(CatalogHydratePayload {
                epoch: workspace_epoch,
                layer_id,
                seq,
                requested_ids,
                outcome,
            }));
            (wakeup)();
        });
        Ok(())
    }

    /// Spawn a non-blocking remote COG (`Visual`) or multi-band (`BandSet`)
    /// open for one hydrated `CatalogTemporalMosaic` scene slot, reusing
    /// [`OpenSlotError::Busy`] / [`OpenSlotError::Offline`] backoff semantics.
    pub(in crate::layers) fn begin_open_catalog_scene(
        &self,
        runtime: &Arc<OverlayRuntime>,
        workspace_epoch: u64,
        layer_id: LayerId,
        req: PendingCatalogSceneOpen,
    ) -> Result<(), String> {
        let PendingCatalogSceneOpen {
            slot_key,
            open_seq,
            provenance,
            spec,
            cancel,
        } = req;
        let tx = self.tx.clone();
        let wakeup = Arc::clone(&runtime.wakeup);
        let ctx_id = slot_key.item_id.clone();
        let send_scene = move |outcome: Result<OpenedSceneData, OpenSlotError>| {
            let _ = tx.send(RemoteOpenResult::CatalogSceneOpen(
                CatalogSceneOpenPayload {
                    epoch: workspace_epoch,
                    layer_id,
                    slot_key,
                    open_seq,
                    provenance,
                    outcome,
                },
            ));
            (wakeup)();
        };
        match spec {
            CatalogSceneOpenSpec::Visual(remote) => {
                self.spawn_remote_single(
                    runtime,
                    workspace_epoch,
                    remote,
                    cancel,
                    move |meta, res| {
                        send_scene(res.map(|(prefetcher, source, frame)| {
                            OpenedSceneData::RemoteSingle {
                                meta,
                                prefetcher,
                                source,
                                frame,
                            }
                        }));
                    },
                )?;
                Ok(())
            }
            CatalogSceneOpenSpec::BandMath { bands, qa } => {
                if bands.is_empty() {
                    return Err("catalog mosaic BandMath scene has no bands".to_owned());
                }
                let validated = validate_band_set_inputs(runtime, bands, qa)?;
                self.spawn_band_set_open(
                    runtime,
                    BandSetOpenSpec {
                        workspace_epoch,
                        context_label: format!("mosaic {layer_id:?} scene {ctx_id}"),
                        validated,
                        cancel,
                    },
                    move |res| {
                        send_scene(super::unpack_band_set_scene_data(
                            res,
                            "catalog mosaic scenes",
                        ));
                    },
                );
                Ok(())
            }
        }
    }
}
