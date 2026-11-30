//! Non-blocking remote COP-DEM GLO-30 `1°×1°` geocell opening for
//! [`RemoteOpenTracker`], distinguishing HTTP `404` ocean/absent geocells from
//! transient errors and releasing the initial head pin immediately on open.

use std::sync::Arc;

use veldmap_core::geo::Frame;
use veldmap_net::RangeOpenError;
use veldmap_raster::{ExternalBandMeta, RasterSource};

use super::super::LayerId;
use super::super::asset::{RemoteAssetMeta, StacCogAuthMode};
use super::super::dem_mosaic::{GeocellCoord, PendingGeocellLoad};
use super::super::opener::open_remote_cog_source;
use super::super::prefetch::RemotePrefetcher;
use super::super::runtime::OverlayRuntime;
use super::single::{
    OpenCallbackGuard, OpenSlotError, RemoteAssetMetaInput, build_remote_asset_meta,
};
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
    /// `DemMosaic` geocell, routing HTTP `404` cleanly to
    /// [`DemMosaicGeocellOutcome::NotFound`] for negative ocean caching.
    pub(in crate::layers) fn begin_open_dem_mosaic_geocell(
        &self,
        runtime: &Arc<OverlayRuntime>,
        workspace_epoch: u64,
        layer_id: LayerId,
        load: PendingGeocellLoad,
    ) -> Result<(), String> {
        let net = runtime.online_net()?;
        let PendingGeocellLoad {
            coord,
            open_seq,
            url,
            cancel,
        } = load;
        let external_bands = vec![ExternalBandMeta {
            scale: None,
            offset: None,
            nodata: None,
            unit: Some("m".to_owned()),
        }];
        let (trimmed_url, meta) = build_remote_asset_meta(
            RemoteAssetMetaInput {
                url,
                auth_mode: StacCogAuthMode::None,
                external_bands: external_bands.clone(),
                is_scl: false,
                stac_item_href: None,
                asset_key: None,
                refresh_policy: None,
            },
            Some(&coord.short_label()),
        )?;

        let open_id = self.alloc_open_id();
        let tx = self.tx.clone();
        let wakeup = Arc::clone(&runtime.wakeup);
        let rt = Arc::clone(runtime);
        let handle = net.handle().clone();

        let guard = OpenCallbackGuard::<DemMosaicGeocellOutcome>::new(
            move |res| {
                let outcome = match res {
                    Ok(outcome) => outcome,
                    Err(OpenSlotError::Busy) => DemMosaicGeocellOutcome::Busy,
                    Err(OpenSlotError::Offline) => DemMosaicGeocellOutcome::Offline,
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
            &cancel,
            "remote geocell open interrupted before completion",
        );

        handle.spawn(async move {
            let prefetcher = match RemotePrefetcher::open_http_range_async(
                &net,
                &trimmed_url,
                Vec::new(),
                &cancel,
            )
            .await
            {
                Ok(src) => src,
                Err(err) if err.is_cancelled() => return,
                Err(RangeOpenError::Offline) => {
                    guard.resolve(Ok(DemMosaicGeocellOutcome::Offline));
                    return;
                }
                Err(RangeOpenError::HttpStatus { code: 404, .. }) => {
                    guard.resolve(Ok(DemMosaicGeocellOutcome::NotFound));
                    return;
                }
                Err(err) => {
                    guard.resolve(Err(OpenSlotError::Failed(err.to_string())));
                    return;
                }
            };
            if cancel.is_cancelled() {
                return;
            }

            let job_rt = Arc::clone(&rt);
            let job_cancel = cancel.clone();
            guard.submit_job(
                &rt,
                &rt.remote_pool,
                open_id,
                "remote I/O pool is shutting down",
                move || {
                    open_remote_cog_source(
                        &prefetcher,
                        &external_bands,
                        &job_rt.budget,
                        &job_cancel,
                    )
                    .map(|(source, frame)| {
                        DemMosaicGeocellOutcome::Opened(Box::new(OpenedDemMosaicGeocell {
                            meta,
                            prefetcher,
                            source,
                            frame,
                        }))
                    })
                    .map_err(|e| OpenSlotError::Failed(e.message))
                },
            );
        });

        Ok(())
    }
}
