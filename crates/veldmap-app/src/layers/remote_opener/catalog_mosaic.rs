//! Non-blocking Tier-1 catalog discovery, Tier-2 batch item hydration, and
//! remote COG / BandSet scene opening dispatch for `CatalogTemporalMosaic` on
//! [`RemoteOpenTracker`].

use std::sync::{Arc, Mutex};

use veldmap_core::sync::{CancelToken, lock_unpoisoned};
use veldmap_net::{CatalogCell, CatalogTickPage, StacError, StacItem, YearMonth};
use veldmap_raster::{DecodeJob, DecodeJobKey};

use super::super::LayerId;
use super::super::mosaic::{
    CatalogSceneOpenSpec, CatalogSceneSlotKey, PendingCatalogDiscover, PendingCatalogHydrate,
    PendingCatalogSceneOpen, SceneProvenance,
};
use super::super::runtime::OverlayRuntime;
use super::band_set::{BandSetOpenSpec, validate_band_set_inputs_with_policy};
use super::single::OpenSlotError;
use super::{OpenedSceneData, RemoteOpenResult, RemoteOpenTracker};

/// Completed Tier-1 catalog discovery page payload.
pub(in crate::layers) struct CatalogDiscoverPayload {
    pub(in crate::layers) epoch: u64,
    pub(in crate::layers) layer_id: LayerId,
    pub(in crate::layers) mgrs_tile: String,
    pub(in crate::layers) month: YearMonth,
    pub(in crate::layers) revalidate: bool,
    pub(in crate::layers) outcome: Result<Arc<CatalogTickPage>, StacError>,
}

/// Completed Tier-2 batched item hydration payload.
pub(in crate::layers) struct CatalogHydratePayload {
    pub(in crate::layers) epoch: u64,
    pub(in crate::layers) layer_id: LayerId,
    pub(in crate::layers) seq: u64,
    pub(in crate::layers) requested_ids: Vec<String>,
    pub(in crate::layers) allow_network: bool,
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

type CatalogResultCallback<T> = Box<dyn FnOnce(Result<T, StacError>) + Send>;

/// RAII drop guard guaranteeing cache-only air-gapped discover/hydrate jobs
/// submitted onto `remote_pool` always settle their callback (delivering
/// `Err(StacError::Cancelled)` on pool saturation, eviction, or panic).
struct CatalogPoolGuard<T> {
    on_done: Arc<Mutex<Option<CatalogResultCallback<T>>>>,
}

impl<T: Send + 'static> CatalogPoolGuard<T> {
    fn new(on_done: impl FnOnce(Result<T, StacError>) + Send + 'static) -> Self {
        Self {
            on_done: Arc::new(Mutex::new(Some(Box::new(on_done)))),
        }
    }

    fn resolve(self, res: Result<T, StacError>) {
        if let Some(cb) = lock_unpoisoned(&self.on_done).take() {
            cb(res);
        }
    }

    fn submit_job(
        self,
        rt: &OverlayRuntime,
        open_id: u64,
        cancel: CancelToken,
        work: impl FnOnce() -> Result<T, StacError> + Send + 'static,
    ) {
        let reject_slot = Arc::clone(&self.on_done);
        let job_cancel = cancel.clone();
        let job = DecodeJob {
            key: DecodeJobKey::Open(open_id),
            priority: veldmap_core::tile::TilePriority::default(),
            queued_bytes: 16 * 1024,
            cancel,
            work: Box::new(move || {
                if job_cancel.is_cancelled() {
                    self.resolve(Err(StacError::Cancelled));
                } else {
                    self.resolve(work());
                }
            }),
        };
        let _ = rt.try_submit_guarded(&rt.remote_pool, job, true, move || {
            if let Some(cb) = lock_unpoisoned(&reject_slot).take() {
                cb(Err(StacError::Cancelled));
            }
        });
    }
}

impl<T> Drop for CatalogPoolGuard<T> {
    fn drop(&mut self) {
        if let Some(cb) = lock_unpoisoned(&self.on_done).take() {
            cb(Err(StacError::Cancelled));
        }
    }
}

fn missing_catalog_provider_error(sensor_profile_id: Option<&str>) -> String {
    match sensor_profile_id.map(str::trim).filter(|id| !id.is_empty()) {
        Some(id) => format!("No catalog provider is registered for sensor profile `{id}`"),
        None => "No catalog provider is configured".to_owned(),
    }
}

impl RemoteOpenTracker {
    /// Spawn a non-blocking Tier-1 catalog month-tick discovery onto
    /// `NetContext`, or onto the plain OS `remote_pool` thread pool when
    /// `NetContext` is absent in `--offline` air-gap mode (serving warm
    /// `catalog.sqlite3` hits with zero Tokio runtime or sockets).
    pub(in crate::layers) fn begin_catalog_discover(
        &self,
        runtime: &Arc<OverlayRuntime>,
        workspace_epoch: u64,
        layer_id: LayerId,
        req: PendingCatalogDiscover,
    ) -> Result<(), String> {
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
        let revalidate = req.revalidate;
        let on_done = move |outcome| {
            let _ = tx.send(RemoteOpenResult::CatalogDiscover(CatalogDiscoverPayload {
                epoch: workspace_epoch,
                layer_id,
                mgrs_tile,
                month,
                revalidate,
                outcome,
            }));
            (wakeup)();
        };
        if let Some(net) = runtime.net() {
            net.spawn_catalog_discover(
                provider,
                cell,
                month,
                req.allow_network,
                revalidate,
                req.cancel,
                on_done,
            );
        } else {
            let open_id = self.alloc_open_id();
            let cancel = req.cancel;
            let job_cancel = cancel.clone();
            CatalogPoolGuard::new(on_done).submit_job(runtime, open_id, cancel, move || {
                pollster::block_on(provider.discover_month_ticks_swr(
                    cell,
                    month,
                    false,
                    revalidate,
                    &job_cancel,
                ))
            });
        }
        Ok(())
    }

    /// Spawn a non-blocking Tier-2 batched item hydration onto `NetContext`, or
    /// onto `remote_pool` in `--offline` air-gap mode (serving warm
    /// `stac_items` disk hits with zero Tokio runtime or sockets).
    pub(in crate::layers) fn begin_catalog_hydrate(
        &self,
        runtime: &Arc<OverlayRuntime>,
        workspace_epoch: u64,
        layer_id: LayerId,
        req: PendingCatalogHydrate,
    ) -> Result<(), String> {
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
        let net = runtime.net();
        let allow_network = req.allow_network && net.is_some();
        let on_done = move |outcome| {
            let _ = tx.send(RemoteOpenResult::CatalogHydrate(CatalogHydratePayload {
                epoch: workspace_epoch,
                layer_id,
                seq,
                requested_ids,
                allow_network,
                outcome,
            }));
            (wakeup)();
        };
        if let Some(net) = net {
            net.spawn_catalog_hydrate(provider, req.item_ids, allow_network, req.cancel, on_done);
        } else {
            let open_id = self.alloc_open_id();
            let cancel = req.cancel;
            let job_cancel = cancel.clone();
            let item_ids = req.item_ids;
            CatalogPoolGuard::new(on_done).submit_job(runtime, open_id, cancel, move || {
                pollster::block_on(provider.hydrate_items_with_policy(
                    &item_ids,
                    false,
                    &job_cancel,
                ))
            });
        }
        Ok(())
    }

    /// Spawn a non-blocking remote COG (`Visual`) or multi-band (`BandSet`)
    /// open for one hydrated `CatalogTemporalMosaic` scene slot, allowing warm
    /// `cog_headers` hits to open locally with zero HTTP even while Offline or
    /// Metered, and reusing [`OpenSlotError::Busy`] / [`OpenSlotError::Offline`]
    /// backoff semantics on cache miss.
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
            allow_network,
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
                self.spawn_remote_single_with_policy(
                    runtime,
                    workspace_epoch,
                    remote,
                    false,
                    allow_network,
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
                let validated =
                    validate_band_set_inputs_with_policy(runtime, bands, qa, false, allow_network)?;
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
