//! Non-blocking remote COP-DEM GLO-30 `1°×1°` geocell opening for
//! [`RemoteOpenTracker`], distinguishing HTTP `404` ocean/absent geocells from
//! transient errors and releasing the initial head pin immediately on open.

use std::sync::Arc;

use veldmap_core::geo::Frame;
use veldmap_raster::{ExternalBandMeta, RasterSource};

use super::super::asset::{RemoteAssetMeta, StacCogAuthMode};
use super::super::dem_mosaic::{GeocellCoord, PendingGeocellLoad};
use super::super::prefetch::RemotePrefetcher;
use super::super::runtime::OverlayRuntime;
use super::super::{LayerId, RemoteCogSourceSpec};
use super::single::OpenSlotError;
use super::{RemoteOpenResult, RemoteOpenTracker};

/// Opened remote geocell payload boxed inside [`DemMosaicGeocellOutcome::Opened`].
pub(in crate::layers) struct OpenedDemMosaicGeocell {
    pub(in crate::layers) meta: RemoteAssetMeta,
    pub(in crate::layers) prefetcher: RemotePrefetcher,
    pub(in crate::layers) source: Arc<dyn RasterSource>,
    pub(in crate::layers) frame: Frame,
}

/// Settled outcome of an asynchronous `DemMosaic` `1°×1°` geocell open.
pub(in crate::layers) enum DemMosaicGeocellOutcome {
    Opened(Box<OpenedDemMosaicGeocell>),
    /// Server returned HTTP `404 Not Found` (absent / open-ocean geocell).
    NotFound,
    /// Aborted because Offline Mode is active.
    Offline,
    /// Remote I/O worker pool was momentarily full (`SubmitError::Full`);
    /// reset slot to `Unloaded` and retry after submit backoff.
    Busy,
    Failed(String),
}

/// Completed payload for one `DemMosaic` geocell background open.
pub(in crate::layers) struct DemMosaicGeocellOpenPayload {
    pub(in crate::layers) epoch: u64,
    pub(in crate::layers) layer_id: LayerId,
    pub(in crate::layers) coord: GeocellCoord,
    pub(in crate::layers) open_seq: u64,
    pub(in crate::layers) outcome: DemMosaicGeocellOutcome,
}

impl RemoteOpenTracker {
    /// Queue a non-blocking HTTP Range + IFD open for a single `1°×1°`
    /// `DemMosaic` geocell via [`Self::spawn_remote_single_with_policy`],
    /// allowing warm `cog_headers` hits to open locally with zero HTTP even
    /// under `--offline` air-gap (`net == None`), runtime Offline Mode, or
    /// `Pause / Metered`, while routing HTTP `404` cleanly to
    /// [`DemMosaicGeocellOutcome::NotFound`] for negative ocean caching.
    pub(in crate::layers) fn begin_open_dem_mosaic_geocell(
        &self,
        runtime: &Arc<OverlayRuntime>,
        workspace_epoch: u64,
        layer_id: LayerId,
        load: PendingGeocellLoad,
    ) -> Result<(), String> {
        let PendingGeocellLoad {
            coord,
            open_seq,
            url,
            allow_network,
            cancel,
        } = load;
        let remote = RemoteCogSourceSpec {
            url,
            auth_mode: StacCogAuthMode::None,
            extra_headers: Vec::new(),
            external_bands: vec![ExternalBandMeta {
                scale: None,
                offset: None,
                nodata: None,
                unit: Some("m".to_owned()),
            }],
            stac_item_href: None,
            asset_key: None,
            refresh_policy: None,
        };
        let tx = self.tx.clone();
        let wakeup = Arc::clone(&runtime.wakeup);
        self.spawn_remote_single_with_policy(
            runtime,
            workspace_epoch,
            remote,
            false,
            allow_network,
            cancel,
            move |meta, res| {
                let outcome = match res {
                    Ok((prefetcher, source, frame)) => {
                        DemMosaicGeocellOutcome::Opened(Box::new(OpenedDemMosaicGeocell {
                            meta,
                            prefetcher,
                            source,
                            frame,
                        }))
                    }
                    Err(OpenSlotError::NotFound(_)) => DemMosaicGeocellOutcome::NotFound,
                    Err(OpenSlotError::Offline) => DemMosaicGeocellOutcome::Offline,
                    Err(OpenSlotError::Busy) => DemMosaicGeocellOutcome::Busy,
                    Err(OpenSlotError::Failed(err)) => DemMosaicGeocellOutcome::Failed(err),
                };
                let _ = tx.send(RemoteOpenResult::DemMosaicGeocell(
                    DemMosaicGeocellOpenPayload {
                        epoch: workspace_epoch,
                        layer_id,
                        coord,
                        open_seq,
                        outcome,
                    },
                ));
                (wakeup)();
            },
        )
        .map_err(|err| format!("{}: {err}", coord.short_label()))
    }
}
