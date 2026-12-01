//! Two-lane pointwise/pass decode scheduling (two-sweep round-robin across
//! active scenes and bands), RAII flight guards, shared remote-COG range
//! coalescing/prefetching, and worker execution over [`super::disk_cache`].

mod band_stats;
mod pass;
mod pointwise;

pub(super) use band_stats::BandStatsTracker;

use std::collections::VecDeque;
use std::sync::Arc;

use veldmap_core::io::IoError;
use veldmap_core::sync::{CancelGuard, CancelToken};
use veldmap_core::tile::TileKey;
use veldmap_net::NetContext;
use veldmap_raster::{
    AdmittedTile, DEFAULT_COALESCE_GAP_BYTES, PrefetchPlan, RasterError, RasterSource, ServeMode,
};

use crate::gpu_tiles::{GpuTileCache, PendingUploads};

use super::asset::RasterAsset;
use super::live_remote::{LiveRefreshError, LiveRemoteHandle};
use super::prefetch::{RemotePin, RemotePrefetcher};
use super::runtime::OverlayRuntime;

use self::pass::{PassJobSpec, submit_pass_job};
use self::pointwise::submit_pointwise_job;

/// Deferred per-asset ladder scheduling work collected during Phase 3 patch
/// assembly so all active scenes, bands, and `QA` masks schedule together via
/// [`schedule_assets_two_sweep_round_robin`].
pub(super) struct ScheduledAssetWork<'a> {
    pub(super) asset: &'a RasterAsset,
    pub(super) ladder_cells: Vec<(u8, Vec<(u32, u32)>)>,
    /// `true` for background adjacent-epoch prefetch (`active_idx ± 1`), which
    /// schedules strictly after primary rendered assets.
    pub(super) is_prefetch: bool,
}

/// Scoped cancellation link binding a job's caller [`CancelToken`] to the
/// runtime's background auto-stream pause gate when `gate_auto_stream` is
/// `true`. Dropping it automatically unregisters the pause callback.
struct AutoStreamScope<'a> {
    caller_cancel: &'a CancelToken,
    linked: Option<(CancelToken, CancelToken, CancelGuard)>,
}

impl<'a> AutoStreamScope<'a> {
    /// Enter a job execution scope. When `gate_auto_stream` is `true`, returns
    /// `None` immediately if background auto-streaming is currently halted
    /// (Offline Mode or Pause / Metered); otherwise links `caller_cancel` to
    /// the active auto-stream pause token.
    fn enter(
        rt: &OverlayRuntime,
        caller_cancel: &'a CancelToken,
        gate_auto_stream: bool,
    ) -> Option<Self> {
        if !gate_auto_stream {
            return Some(Self {
                caller_cancel,
                linked: None,
            });
        }
        if rt.is_offline() {
            return None;
        }
        let pause_tok = rt.active_auto_stream_token()?;
        let linked_cancel = caller_cancel.child_token();
        let cancel_on_pause = linked_cancel.clone();
        let guard = pause_tok.on_cancel_guarded(move || cancel_on_pause.cancel());
        Some(Self {
            caller_cancel,
            linked: Some((linked_cancel, pause_tok, guard)),
        })
    }

    fn cancel_token(&self) -> &CancelToken {
        self.linked
            .as_ref()
            .map_or(self.caller_cancel, |(linked, _, _)| linked)
    }

    /// Return `true` when cancellation was caused by engaging Pause / Metered
    /// rather than caller cancellation.
    fn cancelled_by_pause(&self) -> bool {
        !self.caller_cancel.is_cancelled()
            && self
                .linked
                .as_ref()
                .is_some_and(|(_, pause_tok, _)| pause_tok.is_cancelled())
    }
}

/// Coalesce `plan` and asynchronously prefetch/pin all needed remote blocks or
/// objects on `prefetcher`, returning `Ok(None)` when `plan` is empty.
async fn prefetch_remote_plan(
    prefetcher: &RemotePrefetcher,
    plan: PrefetchPlan,
    cancel: &CancelToken,
) -> Result<Option<RemotePin>, IoError> {
    prefetcher
        .prefetch_async(plan, DEFAULT_COALESCE_GAP_BYTES, cancel)
        .await
}

/// Typed failure returned by [`prefetch_live_remote_with_retry`].
enum LivePrefetchError {
    Cancelled,
    Offline,
    Busy,
    Plan(RasterError),
    Io(IoError),
    Refresh(String),
}

/// Plan and asynchronously prefetch/pin a live remote streaming operation
/// (`pointwise` tile or `band_stats`), performing at most one coalesced STAC
/// `401`/`403` URL refresh + `remote_pool` COG reopen via [`LiveRemoteHandle`]
/// when a presigned/SAS token expires mid-session.
async fn prefetch_live_remote_with_retry<F>(
    live: &LiveRemoteHandle,
    net: &Arc<NetContext>,
    rt: &Arc<OverlayRuntime>,
    cancel: &CancelToken,
    mut build_plan: F,
) -> Result<(Arc<dyn RasterSource>, Option<RemotePin>), LivePrefetchError>
where
    F: FnMut(&dyn RasterSource) -> Result<PrefetchPlan, RasterError>,
{
    let mut snap = live.snapshot();
    let mut refreshed_once = false;
    loop {
        if cancel.is_cancelled() {
            return Err(LivePrefetchError::Cancelled);
        }
        let plan = match build_plan(snap.source.as_ref()) {
            Ok(plan) => plan,
            Err(err) if err.is_cancelled() => return Err(LivePrefetchError::Cancelled),
            Err(RasterError::Io(ref io_err)) if io_err.is_offline() => {
                return Err(LivePrefetchError::Offline);
            }
            Err(err) => return Err(LivePrefetchError::Plan(err)),
        };
        match prefetch_remote_plan(&snap.prefetcher, plan, cancel).await {
            Ok(pin) => return Ok((snap.source, pin)),
            Err(err) if err.is_cancelled() => return Err(LivePrefetchError::Cancelled),
            Err(err) if err.is_offline() => return Err(LivePrefetchError::Offline),
            Err(err)
                if matches!(err.http_status(), Some(401 | 403))
                    && !refreshed_once
                    && live.can_refresh() =>
            {
                refreshed_once = true;
                snap = match live
                    .refresh_after_auth_failure(snap.generation, net, rt, cancel)
                    .await
                {
                    Ok(updated) => updated,
                    Err(LiveRefreshError::Cancelled) => return Err(LivePrefetchError::Cancelled),
                    Err(LiveRefreshError::Offline) => return Err(LivePrefetchError::Offline),
                    Err(LiveRefreshError::Busy) => return Err(LivePrefetchError::Busy),
                    Err(LiveRefreshError::Failed(msg)) => {
                        return Err(LivePrefetchError::Refresh(msg));
                    }
                };
            }
            Err(err) => return Err(LivePrefetchError::Io(err)),
        }
    }
}

/// Schedule missing tiles across all active scenes, bands, and `QA` masks in
/// two sweeps:
/// - **Sweep 1 (`depth = 0`)**: coarsest fitting rung round-robin across every
///   asset so multi-band recipes and multi-scene mosaics flip `all_ready`
///   immediately instead of letting one band's finer rungs starve sibling
///   bands or `QA`.
/// - **Sweep 2 (`depth >= 1`)**: finer rungs round-robin across unblocked
///   assets whose coarser rungs are already resident in `GpuTileCache`.
///
/// Primary rendered assets (`is_prefetch == false`) always schedule ahead of
/// adjacent background prefetch assets (`is_prefetch == true`). Local and
/// remote saturation flags stay independent, and any unsubmitted admitted
/// tiles on saturation are deterministically cancelled from `TileScheduler`.
pub(super) fn schedule_assets_two_sweep_round_robin(
    work: &[ScheduledAssetWork<'_>],
    runtime: &Arc<OverlayRuntime>,
    gpu_cache: &GpuTileCache,
    pending: &PendingUploads,
) {
    schedule_assets_two_sweep_round_robin_with(
        work,
        runtime,
        gpu_cache,
        pending,
        |asset, tile, rt| {
            submit_pointwise_job(
                tile,
                asset.source(),
                asset.live_remote(),
                asset.fingerprint_hex(),
                asset.nodata_override(),
                rt,
            )
        },
    );
}

fn schedule_assets_two_sweep_round_robin_with<F>(
    work: &[ScheduledAssetWork<'_>],
    runtime: &Arc<OverlayRuntime>,
    gpu_cache: &GpuTileCache,
    pending: &PendingUploads,
    mut submit_pointwise: F,
) where
    F: FnMut(&RasterAsset, AdmittedTile, &Arc<OverlayRuntime>) -> bool,
{
    if work.is_empty() {
        return;
    }
    let primary: Vec<&ScheduledAssetWork<'_>> = work.iter().filter(|w| !w.is_prefetch).collect();
    let prefetch: Vec<&ScheduledAssetWork<'_>> = work.iter().filter(|w| w.is_prefetch).collect();

    let mut local_saturated = false;
    let mut remote_saturated = false;
    if !primary.is_empty() {
        schedule_group_two_sweep(
            &primary,
            runtime,
            gpu_cache,
            pending,
            &mut local_saturated,
            &mut remote_saturated,
            &mut submit_pointwise,
        );
    }
    if !prefetch.is_empty() {
        schedule_group_two_sweep(
            &prefetch,
            runtime,
            gpu_cache,
            pending,
            &mut local_saturated,
            &mut remote_saturated,
            &mut submit_pointwise,
        );
    }
}

struct FittingRung<'a> {
    rung: u8,
    cells: &'a [(u32, u32)],
    serve: ServeMode,
}

fn schedule_group_two_sweep<F>(
    items: &[&ScheduledAssetWork<'_>],
    runtime: &Arc<OverlayRuntime>,
    gpu_cache: &GpuTileCache,
    pending: &PendingUploads,
    local_saturated: &mut bool,
    remote_saturated: &mut bool,
    submit_pointwise: &mut F,
) where
    F: FnMut(&RasterAsset, AdmittedTile, &Arc<OverlayRuntime>) -> bool,
{
    let fitting_rungs: Vec<Vec<FittingRung<'_>>> = items
        .iter()
        .map(|item| {
            item.ladder_cells
                .iter()
                .filter_map(|(rung, cells)| {
                    if cells.is_empty() {
                        return None;
                    }
                    let plan = item.asset.meta().level(*rung)?;
                    plan.fits.then_some(FittingRung {
                        rung: *rung,
                        cells: cells.as_slice(),
                        serve: plan.serve,
                    })
                })
                .collect()
        })
        .collect();

    let max_depth = fitting_rungs.iter().map(Vec::len).max().unwrap_or(0);
    if max_depth == 0 {
        return;
    }

    let mut blocked = vec![false; items.len()];

    for depth in 0..max_depth {
        let mut rr_queues: Vec<(usize, VecDeque<AdmittedTile>)> = Vec::new();

        for (idx, item) in items.iter().enumerate() {
            if blocked[idx] {
                continue;
            }
            let Some(&FittingRung {
                rung,
                cells: rung_cells,
                serve,
            }) = fitting_rungs[idx].get(depth)
            else {
                continue;
            };
            let asset = item.asset;
            let is_remote = asset.source().is_remote();
            let candidates: Vec<TileKey> = rung_cells
                .iter()
                .map(|&(x, y)| asset.meta().tile_key(rung, x, y))
                .collect();

            match serve {
                ServeMode::Pointwise => {
                    if (is_remote && *remote_saturated) || (!is_remote && *local_saturated) {
                        blocked[idx] = true;
                        continue;
                    }
                    let (admitted, rung_unfinished) = runtime.admit_pointwise_rung(
                        asset.meta(),
                        rung,
                        &candidates,
                        gpu_cache,
                        pending,
                    );
                    if rung_unfinished {
                        blocked[idx] = true;
                    }
                    if !admitted.is_empty() {
                        rr_queues.push((idx, VecDeque::from(admitted)));
                    }
                }
                ServeMode::Pass { from } => {
                    let (admitted_pass, pass_active) = runtime.admit_pass_rung(
                        asset.meta(),
                        rung,
                        from,
                        &candidates,
                        gpu_cache,
                        pending,
                    );
                    if let Some(admitted) = admitted_pass {
                        submit_pass_job(PassJobSpec {
                            admitted,
                            wanted_shared: asset.stream().wanted_shared(),
                            source: asset.source(),
                            meta: asset.meta().clone(),
                            fingerprint_hex: asset.fingerprint_hex().to_owned(),
                            nodata_override: asset.nodata_override(),
                            runtime: Arc::clone(runtime),
                        });
                    }
                    if pass_active {
                        blocked[idx] = true;
                    }
                }
            }
        }

        // Submit pointwise tiles round-robin 1 tile per asset across scenes,
        // bands, and QA at this ladder depth.
        loop {
            let mut progressed = false;
            for (asset_idx, queue) in &mut rr_queues {
                let Some(tile) = queue.pop_front() else {
                    continue;
                };
                progressed = true;
                let asset = items[*asset_idx].asset;
                let is_remote = asset.source().is_remote();
                let saturated = if is_remote {
                    *remote_saturated
                } else {
                    *local_saturated
                };
                if saturated {
                    let _ = runtime.cancel_pointwise_in_flight(&tile.key, tile.job_id);
                    blocked[*asset_idx] = true;
                    continue;
                }
                if !submit_pointwise(asset, tile, runtime) {
                    if is_remote {
                        *remote_saturated = true;
                    } else {
                        *local_saturated = true;
                    }
                    blocked[*asset_idx] = true;
                }
            }
            if !progressed {
                break;
            }
        }
    }
}

#[cfg(test)]
#[path = "jobs_tests.rs"]
mod tests;
