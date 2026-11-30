//! Non-blocking `Timeline` epoch opening dispatch on [`RemoteOpenTracker`].

use std::sync::Arc;

use super::super::LayerId;
use super::super::runtime::OverlayRuntime;
use super::super::timeline::{PendingEpochLoad, TimelineEpochSourceSpec};
use super::band_set::{BandSetOpenSpec, validate_band_set_inputs};
use super::single::{OpenSlotError, spawn_local_band_open};
use super::{
    RemoteOpenResult, RemoteOpenTracker, TimelineEpochOpenPayload, TimelineEpochOpenedData,
};

impl RemoteOpenTracker {
    /// Queue a non-blocking open for one epoch inside a `LayerKind::Timeline`
    /// layer, cancelling cleanly via `load.cancel` if the user scrubs away.
    pub(in crate::layers) fn begin_open_timeline_epoch(
        &self,
        runtime: &Arc<OverlayRuntime>,
        workspace_epoch: u64,
        layer_id: LayerId,
        load: PendingEpochLoad,
    ) -> Result<(), String> {
        let PendingEpochLoad {
            epoch_idx,
            open_seq,
            source,
            cancel,
        } = load;
        let tx = self.tx.clone();
        let wakeup = Arc::clone(&runtime.wakeup);
        let send_epoch = move |outcome: Result<TimelineEpochOpenedData, OpenSlotError>| {
            let _ = tx.send(RemoteOpenResult::TimelineEpoch(TimelineEpochOpenPayload {
                epoch: workspace_epoch,
                layer_id,
                epoch_idx,
                open_seq,
                outcome,
            }));
            (wakeup)();
        };
        match source {
            TimelineEpochSourceSpec::LocalSingle { path, crs_override } => {
                if path.as_os_str().is_empty() {
                    return Err("timeline epoch local path cannot be empty".to_owned());
                }
                let open_id = self.alloc_open_id();
                let path_for_res = path.clone();
                let crs_for_res = crs_override.clone();
                spawn_local_band_open(
                    Arc::clone(runtime),
                    open_id,
                    path,
                    crs_override,
                    cancel,
                    move |res| {
                        send_epoch(res.map(|(source, frame)| {
                            TimelineEpochOpenedData::LocalSingle {
                                path: path_for_res,
                                crs_override: crs_for_res,
                                source,
                                frame,
                            }
                        }));
                    },
                );
                Ok(())
            }
            TimelineEpochSourceSpec::RemoteSingle { remote, is_scl } => {
                self.spawn_remote_single(
                    runtime,
                    workspace_epoch,
                    remote,
                    is_scl,
                    cancel,
                    move |meta, res| {
                        send_epoch(res.map(|(prefetcher, source, frame)| {
                            TimelineEpochOpenedData::RemoteSingle {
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
            TimelineEpochSourceSpec::BandMath { bands, scl } => {
                if bands.is_empty() {
                    return Err("timeline BandMath epoch has no bands".to_owned());
                }
                let validated = validate_band_set_inputs(runtime, bands, scl)?;
                self.spawn_band_set_open(
                    runtime,
                    BandSetOpenSpec {
                        workspace_epoch,
                        context_label: format!("timeline {layer_id:?} epoch {epoch_idx}"),
                        validated,
                        cancel,
                    },
                    move |res| {
                        send_epoch(
                            res.map(|(bands, scl)| TimelineEpochOpenedData::BandMath {
                                bands,
                                scl,
                            }),
                        );
                    },
                );
                Ok(())
            }
        }
    }
}
