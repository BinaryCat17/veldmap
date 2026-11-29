//! Non-blocking remote COP-DEM GLO-30 `1°×1°` geocell opening for
//! [`RemoteOpenTracker`], distinguishing HTTP `404` ocean/absent geocells from
//! transient errors and releasing the initial head pin immediately on open.

use std::sync::Arc;

use veldmap_core::geo::Frame;
use veldmap_net::{HttpRangeConfig, HttpRangeSource, RangeOpenError};
use veldmap_raster::{DecodeJob, DecodeJobKey, ExternalBandMeta, RasterSource};

use super::super::LayerId;
use super::super::asset::{RemoteAssetMeta, StacCogAuthMode};
use super::super::dem_mosaic::{GeocellCoord, PendingGeocellLoad};
use super::super::opener::open_remote_cog_source;
use super::super::runtime::OverlayRuntime;
use super::single::{RemoteAssetMetaInput, build_remote_asset_meta};
use super::{RemoteOpenResult, RemoteOpenTracker};

/// Opened remote geocell payload boxed inside [`DemMosaicGeocellOutcome::Opened`].
pub(in crate::layers) struct OpenedDemMosaicGeocell {
    pub(in crate::layers) meta: RemoteAssetMeta,
    pub(in crate::layers) range_source: HttpRangeSource,
    pub(in crate::layers) source: Arc<dyn RasterSource>,
    pub(in crate::layers) frame: Frame,
}

/// Settled outcome of an asynchronous `DemMosaic` `1°×1°` geocell open.
pub(in crate::layers) enum DemMosaicGeocellOutcome {
    Opened(Box<OpenedDemMosaicGeocell>),
    /// Server returned HTTP `404 Not Found` (absent / open-ocean geocell).
    NotFound,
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
        let Some(net) = runtime.net.clone() else {
            return Err("network subsystem is unavailable".to_owned());
        };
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

        let send_outcome = move |outcome: DemMosaicGeocellOutcome| {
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
        };

        handle.spawn(async move {
            let cfg = HttpRangeConfig::default();
            let range_source =
                match HttpRangeSource::open_async(Arc::clone(&net), &trimmed_url, cfg, &cancel)
                    .await
                {
                    Ok(src) => src,
                    Err(err) if err.is_cancelled() => return,
                    Err(RangeOpenError::HttpStatus { code: 404, .. }) => {
                        if !cancel.is_cancelled() {
                            send_outcome(DemMosaicGeocellOutcome::NotFound);
                        }
                        return;
                    }
                    Err(err) => {
                        if !cancel.is_cancelled() {
                            send_outcome(DemMosaicGeocellOutcome::Failed(err.to_string()));
                        }
                        return;
                    }
                };
            if cancel.is_cancelled() {
                return;
            }

            let job_rt = Arc::clone(&rt);
            let job_cancel = cancel.clone();
            let reject_cancel = cancel.clone();
            let send_slot = Arc::new(std::sync::Mutex::new(Some(
                Box::new(send_outcome) as Box<dyn FnOnce(DemMosaicGeocellOutcome) + Send>
            )));
            let send_on_work = Arc::clone(&send_slot);
            let send_on_reject = Arc::clone(&send_slot);
            let job = DecodeJob {
                key: DecodeJobKey::Open(open_id),
                queued_bytes: 64 * 1024,
                cancel,
                work: Box::new(move || {
                    let res = open_remote_cog_source(
                        range_source.clone(),
                        &external_bands,
                        &job_rt.budget,
                        &job_cancel,
                    );
                    if job_cancel.is_cancelled() {
                        return;
                    }
                    let outcome = match res {
                        Ok((source, frame)) => {
                            DemMosaicGeocellOutcome::Opened(Box::new(OpenedDemMosaicGeocell {
                                meta,
                                range_source,
                                source,
                                frame,
                            }))
                        }
                        Err(e) => DemMosaicGeocellOutcome::Failed(e.message),
                    };
                    if let Some(cb) = veldmap_core::sync::lock_unpoisoned(&send_on_work).take() {
                        cb(outcome);
                    }
                }),
            };
            let _ = rt.try_submit_guarded(&rt.remote_pool, job, false, move || {
                if !reject_cancel.is_cancelled()
                    && let Some(cb) = veldmap_core::sync::lock_unpoisoned(&send_on_reject).take()
                {
                    cb(DemMosaicGeocellOutcome::Failed(
                        "remote I/O pool is busy or shutting down".to_owned(),
                    ));
                }
            });
        });

        Ok(())
    }
}
