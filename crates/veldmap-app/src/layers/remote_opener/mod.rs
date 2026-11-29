//! Non-blocking asset opening ([`RemoteOpenTracker`]) for single-asset remote
//! COGs, concurrent multi-asset STAC or heterogeneous local/remote Band Math
//! recipes, and `Timeline` epoch opens.
//!
//! Remote HTTP Range probes & IFD parsing stay isolated on `NetContext` +
//! `veldmap-remote-io` (`remote_pool`), while local band-math / timeline opens
//! execute on `fast_pool` so slow remote HTTP never stalls local SSD work.

mod band_set;
mod dem_mosaic;
mod single;
mod timeline;

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};

use veldmap_core::geo::Frame;
use veldmap_core::sync::{CancelToken, lock_unpoisoned};
use veldmap_net::{HttpRangeSource, StacItemFlightCache};
use veldmap_raster::RasterSource;

use crate::clamp_opacity;

use super::asset::RemoteAssetMeta;
use super::runtime::OverlayRuntime;
use super::{
    BandMathPreset, BandMathStyleSpec, CrsOverride, LayerId, LayerInitOptions,
    RemoteBandMathRequest, RemoteCogRequest, RemoteCogSourceSpec, StacItemRefreshPolicy,
};

use self::band_set::{
    BandSetCollector, BandSetOpenSpec, BandSetOutcome, ValidatedBandAsset, ValidatedBandSet,
    validate_band_set_inputs,
};
pub(super) use self::dem_mosaic::{DemMosaicGeocellOpenPayload, DemMosaicGeocellOutcome};
pub(super) use self::single::{
    RemoteAssetMetaInput, RemoteRefreshContext, build_remote_asset_meta,
    fetch_refreshed_range_source, open_range_with_optional_refresh,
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
        range_source: HttpRangeSource,
    },
}

/// One opened constituent local or remote asset for a `BandMath` recipe.
pub(super) struct OpenedBandAsset {
    pub(super) label: String,
    pub(super) origin: OpenedBandAssetOrigin,
    pub(super) source: Arc<dyn RasterSource>,
    pub(super) frame: Frame,
    pub(super) band_index: u16,
}

/// Completed payload of a single remote COG open.
pub(super) struct RemoteSingleOpenPayload {
    pub(super) epoch: u64,
    pub(super) title: String,
    pub(super) meta: RemoteAssetMeta,
    pub(super) options: LayerInitOptions,
    pub(super) fly_to: bool,
    pub(super) restore_id: Option<u64>,
    pub(super) outcome: Result<(HttpRangeSource, Arc<dyn RasterSource>, Frame), String>,
}

/// Completed payload of a multi-asset Band Math open.
pub(super) struct RemoteBandMathOpenPayload {
    pub(super) epoch: u64,
    pub(super) title: String,
    pub(super) display_url: String,
    pub(super) preset: BandMathPreset,
    pub(super) visible: bool,
    pub(super) opacity: f32,
    pub(super) style: Option<BandMathStyleSpec>,
    pub(super) fly_to: bool,
    pub(super) restore_id: Option<u64>,
    pub(super) outcome: BandSetOutcome,
}

/// Completed data for one opened epoch inside a `LayerKind::Timeline` layer.
pub(super) enum TimelineEpochOpenedData {
    LocalSingle {
        path: PathBuf,
        crs_override: Option<CrsOverride>,
        source: Arc<dyn RasterSource>,
        frame: Frame,
    },
    RemoteSingle {
        meta: RemoteAssetMeta,
        range_source: HttpRangeSource,
        source: Arc<dyn RasterSource>,
        frame: Frame,
    },
    BandMath {
        bands: Vec<OpenedBandAsset>,
        scl: Option<OpenedBandAsset>,
    },
}

/// Completed payload of a single `Timeline` epoch background open.
pub(super) struct TimelineEpochOpenPayload {
    pub(super) epoch: u64,
    pub(super) layer_id: LayerId,
    pub(super) epoch_idx: usize,
    pub(super) open_seq: u64,
    pub(super) outcome: Result<TimelineEpochOpenedData, String>,
}

/// Completed outcome of a background remote COG, Band Math, Timeline epoch, or
/// `DemMosaic` geocell open.
pub(super) enum RemoteOpenResult {
    Single(RemoteSingleOpenPayload),
    BandMath(RemoteBandMathOpenPayload),
    TimelineEpoch(TimelineEpochOpenPayload),
    DemMosaicGeocell(DemMosaicGeocellOpenPayload),
}

/// Manages non-blocking remote COG, multi-asset Band Math, and `Timeline` epoch
/// open requests, routing remote HTTP Range probes onto `NetContext` +
/// `remote_pool` and local band/timeline opens onto `fast_pool`.
pub(super) struct RemoteOpenTracker {
    next_open_id: AtomicU64,
    tx: Sender<RemoteOpenResult>,
    rx: Receiver<RemoteOpenResult>,
    item_flight_cache: StacItemFlightCache,
}

impl RemoteOpenTracker {
    pub(super) fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            next_open_id: AtomicU64::new(1),
            tx,
            rx,
            item_flight_cache: StacItemFlightCache::new(),
        }
    }

    fn alloc_open_id(&self) -> u64 {
        self.next_open_id.fetch_add(1, Ordering::Relaxed)
    }

    pub(super) fn item_flight_cache(&self) -> StacItemFlightCache {
        self.item_flight_cache.clone()
    }

    fn build_refresh_ctx(
        &self,
        epoch: u64,
        meta: &RemoteAssetMeta,
        policy: Option<StacItemRefreshPolicy>,
    ) -> Option<RemoteRefreshContext> {
        let policy = policy?;
        let stac_item_href = meta.stac_item_href.clone()?;
        let asset_key = meta.asset_key.clone()?;
        Some(RemoteRefreshContext {
            epoch,
            stac_item_href,
            asset_key,
            expected_canonical_url: meta.canonical_url.clone(),
            policy,
            flight_cache: self.item_flight_cache.clone(),
        })
    }

    /// Validate a single [`RemoteCogSourceSpec`] and spawn its non-blocking
    /// HTTP Range + IFD open onto `NetContext` + `remote_pool`, passing the
    /// resolved [`RemoteAssetMeta`] and open outcome into `on_done`.
    fn spawn_remote_single<F>(
        &self,
        runtime: &Arc<OverlayRuntime>,
        epoch: u64,
        remote: RemoteCogSourceSpec,
        is_scl: bool,
        cancel: CancelToken,
        on_done: F,
    ) -> Result<(), String>
    where
        F: FnOnce(RemoteAssetMeta, Result<(HttpRangeSource, Arc<dyn RasterSource>, Frame), String>)
            + Send
            + 'static,
    {
        let Some(net) = runtime.net.clone() else {
            return Err("network subsystem is unavailable".to_owned());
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
                is_scl,
                stac_item_href,
                asset_key,
                refresh_policy: refresh_policy.clone(),
            },
            None,
        )?;
        let refresh = self.build_refresh_ctx(epoch, &meta, refresh_policy);
        let open_id = self.alloc_open_id();

        spawn_remote_asset_open(
            RemoteAssetOpenSpec {
                net,
                rt: Arc::clone(runtime),
                open_id,
                url: trimmed_url,
                extra_headers,
                external_bands,
                refresh,
                cancel,
            },
            move |outcome| on_done(meta, outcome),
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
            is_scl,
            visible,
            opacity,
            style,
            fly_to,
            restore_id,
        } = request;
        let options = LayerInitOptions {
            visible,
            opacity: clamp_opacity(opacity),
            crs_override: None,
            style,
        };
        let tx = self.tx.clone();
        let wakeup = Arc::clone(&runtime.wakeup);
        let cancel = workspace_cancel.child_token();

        self.spawn_remote_single(
            runtime,
            epoch,
            remote,
            is_scl,
            cancel,
            move |meta, outcome| {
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
                    outcome,
                }));
                (wakeup)();
            },
        )
    }

    fn spawn_validated_band_asset(
        &self,
        runtime: &Arc<OverlayRuntime>,
        workspace_epoch: u64,
        asset: ValidatedBandAsset,
        cancel: CancelToken,
        on_done: impl FnOnce(Result<OpenedBandAsset, String>) + Send + 'static,
    ) {
        let open_id = self.alloc_open_id();
        match asset {
            ValidatedBandAsset::Local {
                label,
                path,
                crs_override,
                band_index,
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
                                band_index,
                            })
                            .map_err(|err| format!("{label}: {err}"));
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
                refresh_policy,
                band_index,
            } => {
                let refresh = self.build_refresh_ctx(workspace_epoch, &meta, refresh_policy);
                let meta = *meta;
                spawn_remote_asset_open(
                    RemoteAssetOpenSpec {
                        net,
                        rt: Arc::clone(runtime),
                        open_id,
                        url,
                        extra_headers,
                        external_bands,
                        refresh,
                        cancel,
                    },
                    move |res| {
                        let mapped = res
                            .map(|(range_source, source, frame)| OpenedBandAsset {
                                label: label.clone(),
                                origin: OpenedBandAssetOrigin::Remote { meta, range_source },
                                source,
                                frame,
                                band_index,
                            })
                            .map_err(|err| format!("{label}: {err}"));
                        on_done(mapped);
                    },
                );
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
            validated: ValidatedBandSet { bands, scl },
            cancel,
        } = spec;
        let collector = Arc::new(Mutex::new(BandSetCollector::new(
            context_label,
            bands.len(),
            scl.is_some(),
            cancel.clone(),
            on_finish,
        )));

        for (slot, asset) in bands.into_iter().enumerate() {
            let col = Arc::clone(&collector);
            self.spawn_validated_band_asset(
                runtime,
                workspace_epoch,
                asset,
                cancel.clone(),
                move |mapped| {
                    lock_unpoisoned(&col).on_slot_done(Some(slot), mapped);
                },
            );
        }
        if let Some(asset) = scl {
            let col = Arc::clone(&collector);
            self.spawn_validated_band_asset(
                runtime,
                workspace_epoch,
                asset,
                cancel,
                move |mapped| {
                    lock_unpoisoned(&col).on_slot_done(None, mapped);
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
            preset,
            bands,
            scl,
            visible,
            opacity,
            style,
            fly_to,
            restore_id,
        } = request;
        let formula = style
            .as_ref()
            .map_or_else(|| preset.formula(), |s| s.formula);
        let required = formula.required_bands();
        if bands.len() != required {
            return Err(format!(
                "recipe '{}' requires {required} bands, got {}",
                preset.short_label(),
                bands.len()
            ));
        }

        let validated = validate_band_set_inputs(runtime, bands, scl)?;
        let display_url = validated
            .bands
            .first()
            .map(ValidatedBandAsset::display_label)
            .unwrap_or_default();
        let title = if title.trim().is_empty() {
            preset.short_label().to_owned()
        } else {
            title.trim().to_owned()
        };
        let cancel = workspace_cancel.child_token();
        let tx = self.tx.clone();
        let wakeup = Arc::clone(&runtime.wakeup);
        let opacity = clamp_opacity(opacity);
        let context_label = title.clone();

        self.spawn_band_set_open(
            runtime,
            BandSetOpenSpec {
                workspace_epoch: epoch,
                context_label,
                validated,
                cancel,
            },
            move |outcome| {
                let _ = tx.send(RemoteOpenResult::BandMath(RemoteBandMathOpenPayload {
                    epoch,
                    title,
                    display_url,
                    preset,
                    visible,
                    opacity,
                    style,
                    fly_to,
                    restore_id,
                    outcome,
                }));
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
