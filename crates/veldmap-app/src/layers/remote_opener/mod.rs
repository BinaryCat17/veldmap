//! Non-blocking asset opening ([`RemoteOpenTracker`]) for single-asset remote
//! COGs, concurrent multi-asset STAC or heterogeneous local/remote Band Math
//! recipes, and `Timeline` epoch opens.
//!
//! Remote HTTP Range probes & IFD parsing stay isolated on `NetContext` +
//! `veldmap-remote-io` (`remote_pool`), while local band-math / timeline opens
//! execute on `fast_pool` so slow remote HTTP never stalls local SSD work.

mod band_pool;
mod band_set;
mod catalog_mosaic;
mod dem_mosaic;
mod single;
mod timeline;

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};

use veldmap_core::domain::{QaMaskSchema, find_product_recipe};
use veldmap_core::geo::Frame;
use veldmap_core::sync::{CancelToken, lock_unpoisoned};
use veldmap_core::tile::BandKey;
use veldmap_net::StacItemFlightCache;
use veldmap_raster::RasterSource;

use crate::clamp_opacity;

use super::asset::RemoteAssetMeta;
use super::dem_mosaic::DemMosaicPreset;
use super::prefetch::RemotePrefetcher;
use super::runtime::OverlayRuntime;
use super::{
    BandMathStyleSpec, CrsOverride, LayerId, LayerInitOptions, RemoteBandMathRequest,
    RemoteCogRequest, RemoteCogSourceSpec,
};

use self::band_pool::{
    MAX_SHARED_REMOTE_BAND_POOL_ENTRIES, RemoteBandPoolKey, SharedRemoteBandPool,
};
use self::band_set::{
    BandSetCollector, BandSetOpenSpec, BandSetOutcome, ValidatedBandAsset, ValidatedBandSet,
    validate_band_set_inputs,
};
pub(super) use self::catalog_mosaic::{
    CatalogDiscoverPayload, CatalogHydratePayload, CatalogSceneOpenPayload,
};
pub(super) use self::dem_mosaic::{DemMosaicGeocellOpenPayload, DemMosaicGeocellOutcome};
pub(super) use self::single::{
    OpenSlotError, RemoteAssetMetaInput, RemoteOpenError, RemoteRefreshContext,
    build_remote_asset_meta, fetch_refreshed_prefetcher, open_prefetcher_with_optional_refresh,
};
use self::single::{RemoteAssetOpenSpec, spawn_local_band_open, spawn_remote_asset_open};

/// Origin payload for one opened constituent Band Math asset (local file or
/// remote COG).
pub(super) enum OpenedBandAssetOrigin {
    Local {
        path: PathBuf,
        crs_override: Option<CrsOverride>,
    },
    Remote {
        meta: RemoteAssetMeta,
        prefetcher: RemotePrefetcher,
    },
}

/// One opened constituent local or remote asset for a `BandMath` recipe.
pub(super) struct OpenedBandAsset {
    pub(super) label: String,
    pub(super) origin: OpenedBandAssetOrigin,
    pub(super) source: Arc<dyn RasterSource>,
    pub(super) frame: Frame,
    pub(super) band: BandKey,
}

/// One opened constituent operand for a `BandMath` layer: either a concrete
/// local/remote raster asset or a virtual DEM mosaic preset.
pub(super) enum OpenedBandOperand {
    Asset(Box<OpenedBandAsset>),
    DemMosaic {
        preset: DemMosaicPreset,
        base_url: String,
    },
}

/// Completed payload of a single remote COG open.
pub(super) struct RemoteSingleOpenPayload {
    pub(super) epoch: u64,
    pub(super) title: String,
    pub(super) meta: RemoteAssetMeta,
    pub(super) options: LayerInitOptions,
    pub(super) fly_to: bool,
    pub(super) restore_id: Option<u64>,
    pub(super) outcome: Result<(RemotePrefetcher, Arc<dyn RasterSource>, Frame), String>,
}

/// Completed payload of a multi-asset Band Math open.
pub(super) struct RemoteBandMathOpenPayload {
    pub(super) epoch: u64,
    pub(super) title: String,
    pub(super) display_url: String,
    pub(super) recipe_id: Option<String>,
    pub(super) qa_schema: Option<QaMaskSchema>,
    pub(super) visible: bool,
    pub(super) opacity: f32,
    pub(super) style: Option<BandMathStyleSpec>,
    pub(super) fly_to: bool,
    pub(super) restore_id: Option<u64>,
    pub(super) outcome: BandSetOutcome,
}

/// Completed data for one opened scene slot inside a `Timeline` or
/// `CatalogTemporalMosaic` layer.
pub(super) enum OpenedSceneData {
    LocalSingle {
        path: PathBuf,
        crs_override: Option<CrsOverride>,
        source: Arc<dyn RasterSource>,
        frame: Frame,
    },
    RemoteSingle {
        meta: RemoteAssetMeta,
        prefetcher: RemotePrefetcher,
        source: Arc<dyn RasterSource>,
        frame: Frame,
    },
    BandMath {
        bands: Vec<OpenedBandAsset>,
        qa: Option<OpenedBandAsset>,
    },
}

/// Unpack a completed band-set open result into [`OpenedSceneData::BandMath`],
/// rejecting virtual `DemMosaic` operands (unsupported inside multi-epoch
/// `Timeline` and `CatalogMosaic` scenes).
pub(super) fn unpack_band_set_scene_data(
    res: Result<(Vec<OpenedBandOperand>, Option<OpenedBandAsset>), OpenSlotError>,
    context: &str,
) -> Result<OpenedSceneData, OpenSlotError> {
    res.and_then(|(operands, qa)| {
        let mut assets = Vec::with_capacity(operands.len());
        for op in operands {
            match op {
                OpenedBandOperand::Asset(a) => assets.push(*a),
                OpenedBandOperand::DemMosaic { .. } => {
                    return Err(OpenSlotError::Failed(format!(
                        "DEM mosaic operands are not supported in {context}"
                    )));
                }
            }
        }
        Ok(OpenedSceneData::BandMath { bands: assets, qa })
    })
}

/// Completed payload of a single `Timeline` epoch background open.
pub(super) struct TimelineEpochOpenPayload {
    pub(super) epoch: u64,
    pub(super) layer_id: LayerId,
    pub(super) epoch_idx: usize,
    pub(super) open_seq: u64,
    pub(super) outcome: Result<OpenedSceneData, OpenSlotError>,
}

/// Completed outcome of a background remote COG, Band Math, Timeline epoch,
/// `DemMosaic` geocell, or `CatalogTemporalMosaic` discovery/hydration/scene open.
pub(super) enum RemoteOpenResult {
    Single(RemoteSingleOpenPayload),
    BandMath(Box<RemoteBandMathOpenPayload>),
    TimelineEpoch(TimelineEpochOpenPayload),
    DemMosaicGeocell(DemMosaicGeocellOpenPayload),
    CatalogDiscover(CatalogDiscoverPayload),
    CatalogHydrate(CatalogHydratePayload),
    CatalogSceneOpen(CatalogSceneOpenPayload),
}

/// RAII guard tracking one active standalone remote open (single COG or
/// remote Band Math layer) for unified network telemetry.
struct StandaloneOpenGuard {
    counter: Arc<AtomicUsize>,
}

impl StandaloneOpenGuard {
    fn new(counter: Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        Self { counter }
    }
}

impl Drop for StandaloneOpenGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Manages non-blocking remote COG, multi-asset Band Math, and `Timeline` epoch
/// open requests, routing remote HTTP Range probes onto `NetContext` +
/// `remote_pool` and local band/timeline opens onto `fast_pool`.
pub(super) struct RemoteOpenTracker {
    next_open_id: AtomicU64,
    tx: Sender<RemoteOpenResult>,
    rx: Receiver<RemoteOpenResult>,
    item_flight_cache: StacItemFlightCache,
    band_pool: SharedRemoteBandPool,
    in_flight_standalone_opens: Arc<AtomicUsize>,
}

impl RemoteOpenTracker {
    pub(super) fn new(item_flight_cache: StacItemFlightCache, initial_epoch: u64) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            next_open_id: AtomicU64::new(1),
            tx,
            rx,
            item_flight_cache,
            band_pool: SharedRemoteBandPool::new(
                MAX_SHARED_REMOTE_BAND_POOL_ENTRIES,
                initial_epoch,
            ),
            in_flight_standalone_opens: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub(super) fn clear_band_pool(&self, new_epoch: u64) {
        self.band_pool.clear(new_epoch);
    }

    pub(super) fn in_flight_standalone_opens(&self) -> usize {
        self.in_flight_standalone_opens.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(super) fn band_pool_len(&self) -> usize {
        self.band_pool.len()
    }

    fn alloc_open_id(&self) -> u64 {
        self.next_open_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Validate a single [`RemoteCogSourceSpec`] and spawn its non-blocking
    /// HTTP Range + IFD open onto `NetContext` + `remote_pool`, passing the
    /// resolved [`RemoteAssetMeta`] and open outcome into `on_done`.
    fn spawn_remote_single<F>(
        &self,
        runtime: &Arc<OverlayRuntime>,
        epoch: u64,
        remote: RemoteCogSourceSpec,
        cancel: CancelToken,
        on_done: F,
    ) -> Result<(), String>
    where
        F: FnOnce(
                RemoteAssetMeta,
                Result<(RemotePrefetcher, Arc<dyn RasterSource>, Frame), OpenSlotError>,
            ) + Send
            + 'static,
    {
        self.spawn_remote_single_with_policy(runtime, epoch, remote, true, true, cancel, on_done)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal single-asset remote open dispatch with explicit online/cache policy"
    )]
    fn spawn_remote_single_with_policy<F>(
        &self,
        runtime: &Arc<OverlayRuntime>,
        epoch: u64,
        remote: RemoteCogSourceSpec,
        require_online: bool,
        allow_network: bool,
        cancel: CancelToken,
        on_done: F,
    ) -> Result<(), String>
    where
        F: FnOnce(
                RemoteAssetMeta,
                Result<(RemotePrefetcher, Arc<dyn RasterSource>, Frame), OpenSlotError>,
            ) + Send
            + 'static,
    {
        let net = if require_online {
            Some(runtime.online_net()?)
        } else {
            runtime.net()
        };
        let RemoteCogSourceSpec {
            url,
            auth_mode,
            extra_headers,
            external_bands,
            stac_item_href,
            asset_key,
            refresh_policy,
        } = remote;
        let (trimmed_url, meta) = build_remote_asset_meta(
            RemoteAssetMetaInput {
                url,
                auth_mode,
                external_bands: external_bands.clone(),
                stac_item_href,
                asset_key,
                refresh_policy,
            },
            None,
        )?;
        let pool_key = RemoteBandPoolKey::try_new(
            &trimmed_url,
            &meta.canonical_url,
            meta.asset_key.as_deref(),
            meta.auth_mode,
            &extra_headers,
            &external_bands,
        );
        if let Some(key) = pool_key.as_ref()
            && let Some(cached) = self.band_pool.get(key, epoch, allow_network)
        {
            if !cancel.is_cancelled() {
                on_done(meta, Ok(cached));
            }
            return Ok(());
        }

        let refresh = RemoteRefreshContext::from_meta(epoch, &meta, &self.item_flight_cache);
        let open_id = self.alloc_open_id();
        let band_pool = self.band_pool.clone();

        spawn_remote_asset_open(
            RemoteAssetOpenSpec {
                net,
                rt: Arc::clone(runtime),
                open_id,
                url: trimmed_url,
                extra_headers,
                external_bands,
                refresh,
                allow_network,
                cancel,
            },
            move |outcome| {
                if let Ok((ref prefetcher, ref source, ref frame)) = outcome
                    && let Some(key) = pool_key
                {
                    band_pool.insert(
                        key,
                        epoch,
                        (prefetcher.clone(), Arc::clone(source), frame.clone()),
                    );
                }
                on_done(meta, outcome);
            },
        );
        Ok(())
    }

    /// Queue a non-blocking remote Cloud-Optimized GeoTIFF open onto
    /// `NetContext` + `remote_pool`, completely isolated from local file
    /// open/reload I/O and `fast_pool`.
    pub(super) fn begin_open(
        &self,
        runtime: &Arc<OverlayRuntime>,
        epoch: u64,
        workspace_cancel: &CancelToken,
        request: RemoteCogRequest,
    ) -> Result<(), String> {
        let RemoteCogRequest {
            remote,
            title,
            visible,
            opacity,
            style,
            local_lens,
            fly_to,
            restore_id,
        } = request;
        let options = LayerInitOptions {
            visible,
            opacity: clamp_opacity(opacity),
            crs_override: None,
            style,
            local_lens: local_lens.map(Box::new),
        };
        let tx = self.tx.clone();
        let wakeup = Arc::clone(&runtime.wakeup);
        let cancel = workspace_cancel.child_token();
        let guard = StandaloneOpenGuard::new(Arc::clone(&self.in_flight_standalone_opens));

        self.spawn_remote_single(runtime, epoch, remote, cancel, move |meta, outcome| {
            let _guard = guard;
            let title = if title.trim().is_empty() {
                meta.canonical_url.clone()
            } else {
                title.trim().to_owned()
            };
            let _ = tx.send(RemoteOpenResult::Single(RemoteSingleOpenPayload {
                epoch,
                title,
                meta,
                options,
                fly_to,
                restore_id,
                outcome: outcome.map_err(OpenSlotError::into_message),
            }));
            (wakeup)();
        })
    }

    fn spawn_validated_band_asset(
        &self,
        runtime: &Arc<OverlayRuntime>,
        workspace_epoch: u64,
        asset: ValidatedBandAsset,
        cancel: CancelToken,
        on_done: impl FnOnce(Result<OpenedBandAsset, OpenSlotError>) + Send + 'static,
    ) {
        let open_id = self.alloc_open_id();
        match asset {
            ValidatedBandAsset::Local {
                label,
                path,
                crs_override,
                band,
            } => {
                let path_for_origin = path.clone();
                let crs_for_origin = crs_override.clone();
                spawn_local_band_open(
                    Arc::clone(runtime),
                    open_id,
                    path,
                    crs_override,
                    cancel,
                    move |res| {
                        let mapped = res
                            .map(|(source, frame)| OpenedBandAsset {
                                label: label.clone(),
                                origin: OpenedBandAssetOrigin::Local {
                                    path: path_for_origin,
                                    crs_override: crs_for_origin,
                                },
                                source,
                                frame,
                                band,
                            })
                            .map_err(|err| err.with_prefix(&label));
                        on_done(mapped);
                    },
                );
            }
            ValidatedBandAsset::Remote {
                net,
                label,
                url,
                meta,
                extra_headers,
                external_bands,
                allow_network,
                band,
            } => {
                let pool_key = RemoteBandPoolKey::try_new(
                    &url,
                    &meta.canonical_url,
                    meta.asset_key.as_deref(),
                    meta.auth_mode,
                    &extra_headers,
                    &external_bands,
                );
                if let Some(key) = pool_key.as_ref()
                    && let Some((prefetcher, source, frame)) =
                        self.band_pool.get(key, workspace_epoch, allow_network)
                {
                    if !cancel.is_cancelled() {
                        on_done(Ok(OpenedBandAsset {
                            label,
                            origin: OpenedBandAssetOrigin::Remote {
                                meta: *meta,
                                prefetcher,
                            },
                            source,
                            frame,
                            band,
                        }));
                    }
                    return;
                }
                let refresh = RemoteRefreshContext::from_meta(
                    workspace_epoch,
                    &meta,
                    &self.item_flight_cache,
                );
                let meta = *meta;
                let band_pool = self.band_pool.clone();
                spawn_remote_asset_open(
                    RemoteAssetOpenSpec {
                        net,
                        rt: Arc::clone(runtime),
                        open_id,
                        url,
                        extra_headers,
                        external_bands,
                        refresh,
                        allow_network,
                        cancel,
                    },
                    move |res| {
                        let mapped = res
                            .map(|(prefetcher, source, frame)| {
                                if let Some(key) = pool_key {
                                    band_pool.insert(
                                        key,
                                        workspace_epoch,
                                        (prefetcher.clone(), Arc::clone(&source), frame.clone()),
                                    );
                                }
                                OpenedBandAsset {
                                    label: label.clone(),
                                    origin: OpenedBandAssetOrigin::Remote { meta, prefetcher },
                                    source,
                                    frame,
                                    band,
                                }
                            })
                            .map_err(|err| err.with_prefix(&label));
                        on_done(mapped);
                    },
                );
            }
            ValidatedBandAsset::DemMosaic { label, .. } => {
                on_done(Err(OpenSlotError::Failed(format!(
                    "band '{label}' DEM mosaic cannot be opened as a single raster asset"
                ))));
            }
        }
    }

    fn spawn_band_set_open<F>(
        &self,
        runtime: &Arc<OverlayRuntime>,
        spec: BandSetOpenSpec,
        on_finish: F,
    ) where
        F: FnOnce(BandSetOutcome) + Send + 'static,
    {
        let BandSetOpenSpec {
            workspace_epoch,
            context_label,
            validated: ValidatedBandSet { bands, qa },
            cancel,
        } = spec;
        let collector = Arc::new(Mutex::new(BandSetCollector::new(
            context_label,
            bands.len(),
            qa.is_some(),
            cancel.clone(),
            on_finish,
        )));

        for (slot, asset) in bands.into_iter().enumerate() {
            match asset {
                ValidatedBandAsset::DemMosaic {
                    preset, base_url, ..
                } => {
                    lock_unpoisoned(&collector)
                        .on_band_done(slot, Ok(OpenedBandOperand::DemMosaic { preset, base_url }));
                }
                other => {
                    let col = Arc::clone(&collector);
                    self.spawn_validated_band_asset(
                        runtime,
                        workspace_epoch,
                        other,
                        cancel.clone(),
                        move |mapped| {
                            lock_unpoisoned(&col).on_band_done(
                                slot,
                                mapped.map(|a| OpenedBandOperand::Asset(Box::new(a))),
                            );
                        },
                    );
                }
            }
        }
        if let Some(asset) = qa {
            let col = Arc::clone(&collector);
            self.spawn_validated_band_asset(
                runtime,
                workspace_epoch,
                asset,
                cancel,
                move |mapped| {
                    lock_unpoisoned(&col).on_qa_done(mapped);
                },
            );
        }
    }

    /// Queue a non-blocking concurrent multi-asset STAC or heterogeneous
    /// local/remote Band Math open, producing one `LayerKind::BandMath` layer
    /// and a single camera flight on completion.
    pub(super) fn begin_open_band_math(
        &self,
        runtime: &Arc<OverlayRuntime>,
        epoch: u64,
        workspace_cancel: &CancelToken,
        request: RemoteBandMathRequest,
    ) -> Result<(), String> {
        let RemoteBandMathRequest {
            title,
            recipe_id,
            qa_schema,
            bands,
            qa,
            visible,
            opacity,
            style,
            fly_to,
            restore_id,
        } = request;
        let (required, fallback_label) = if let Some(s) = style.as_ref() {
            (
                s.resolved_mode().required_bands(),
                s.resolved_recipe_label(),
            )
        } else if let Some(rid) = recipe_id.as_deref()
            && let Some(recipe) = find_product_recipe(rid)
        {
            (recipe.required_roles.len(), recipe.short_label)
        } else {
            return Err("band-math request requires either a valid recipe_id or style".to_owned());
        };
        if bands.len() != required {
            return Err(format!(
                "recipe '{fallback_label}' requires {required} bands, got {}",
                bands.len()
            ));
        }

        let validated = validate_band_set_inputs(runtime, bands, qa)?;
        let display_url = validated
            .bands
            .first()
            .map(ValidatedBandAsset::display_label)
            .unwrap_or_default();
        let title = if title.trim().is_empty() {
            fallback_label
        } else {
            title.trim().to_owned()
        };
        let cancel = workspace_cancel.child_token();
        let tx = self.tx.clone();
        let wakeup = Arc::clone(&runtime.wakeup);
        let opacity = clamp_opacity(opacity);
        let context_label = title.clone();
        let has_remote = validated
            .bands
            .iter()
            .chain(validated.qa.iter())
            .any(|asset| matches!(asset, ValidatedBandAsset::Remote { .. }));
        let guard = has_remote
            .then(|| StandaloneOpenGuard::new(Arc::clone(&self.in_flight_standalone_opens)));

        self.spawn_band_set_open(
            runtime,
            BandSetOpenSpec {
                workspace_epoch: epoch,
                context_label,
                validated,
                cancel,
            },
            move |outcome| {
                let _guard = guard;
                let _ = tx.send(RemoteOpenResult::BandMath(Box::new(
                    RemoteBandMathOpenPayload {
                        epoch,
                        title,
                        display_url,
                        recipe_id,
                        qa_schema,
                        visible,
                        opacity,
                        style,
                        fly_to,
                        restore_id,
                        outcome,
                    },
                )));
                (wakeup)();
            },
        );
        Ok(())
    }

    /// Drain all completed remote open results without blocking.
    pub(super) fn drain(&self) -> Vec<RemoteOpenResult> {
        let mut results = Vec::new();
        while let Ok(res) = self.rx.try_recv() {
            results.push(res);
        }
        results
    }
}
