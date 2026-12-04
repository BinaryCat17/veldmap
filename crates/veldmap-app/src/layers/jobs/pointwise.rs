//! Pointwise (`ServeMode::Pointwise`) fast-lane decode jobs and RAII flight guard.

use std::sync::Arc;

use veldmap_core::sync::CancelToken;
use veldmap_core::tile::{DecodedTile, NodataOverride, PixelFormat, RASTER_TILE_SIZE, TileKey};
use veldmap_net::NetContext;
use veldmap_raster::{
    AdmittedTile, DecodeJob, DecodeJobKey, PrefetchPlan, RasterError, RasterSource,
    TileFailureOutcome, generate_stream_tile_mipmaps,
};
use veldmap_storage::DiskTileKey;

use crate::gpu_tiles::tile_spec_bytes;

use super::super::disk_cache::load_cached_tile;
use super::super::live_remote::LiveRemoteHandle;
use super::super::prefetch::RemotePin;
use super::super::runtime::OverlayRuntime;
use super::{AutoStreamScope, LivePrefetchError, prefetch_live_remote_with_retry};

/// RAII guard guaranteeing a pointwise tile never remains stuck in-flight in
/// [`veldmap_raster::TileScheduler`] if its `DecodeJob` is evicted from
/// `DecodeQueue`, cancelled, or panics inside a worker thread.
struct PointwiseFlightGuard {
    runtime: Arc<OverlayRuntime>,
    key: TileKey,
    job_id: u64,
    completed: bool,
}

impl PointwiseFlightGuard {
    fn new(runtime: Arc<OverlayRuntime>, key: TileKey, job_id: u64) -> Self {
        Self {
            runtime,
            key,
            job_id,
            completed: false,
        }
    }

    fn mark_arrived(mut self) {
        self.completed = true;
        if self.runtime.on_pointwise_arrived(&self.key, self.job_id) {
            (self.runtime.wakeup)();
        }
    }

    fn mark_failed(mut self, terminal: bool) {
        self.completed = true;
        let outcome = self
            .runtime
            .on_pointwise_failed(&self.key, self.job_id, terminal);
        // Both RetryEligible and TerminalFailed require re-evaluating scheduling
        // (either to retry or to unblock finer ladder rungs behind a terminal failure).
        if matches!(
            outcome,
            Some(TileFailureOutcome::RetryEligible | TileFailureOutcome::TerminalFailed)
        ) {
            self.runtime.request_reschedule();
        }
    }

    fn mark_offline(mut self) {
        self.completed = true;
        // Suppress re-admission while offline without burning retry budgets,
        // and reschedule once so finer rungs with warm SQLite cache hits can
        // still be checked.
        if self.runtime.on_pointwise_offline(&self.key, self.job_id) {
            self.runtime.request_reschedule();
        }
    }

    fn mark_cancelled(mut self) {
        self.completed = true;
        self.cleanup_cancelled();
    }

    fn cleanup_cancelled(&self) {
        // Only wake/reschedule if `(key, job_id)` was still registered in the
        // scheduler (e.g. evicted from DecodeQueue or panicked). Intentional
        // cancellations via `reconcile_pointwise`, `reset_source`, or `try_submit`
        // rejection already removed the entry and skip spurious wakeups.
        if self
            .runtime
            .cancel_pointwise_in_flight(&self.key, self.job_id)
        {
            self.runtime.request_reschedule();
        }
    }
}

impl Drop for PointwiseFlightGuard {
    fn drop(&mut self) {
        if !self.completed {
            self.cleanup_cancelled();
        }
    }
}

fn deliver_pointwise_tile(
    rt: &OverlayRuntime,
    tile_key: TileKey,
    tile: DecodedTile,
    cancel: &CancelToken,
    guard: PointwiseFlightGuard,
) -> bool {
    if matches!(
        rt.done_tx.send_if_uncancelled((tile_key, tile), cancel),
        Ok(true)
    ) {
        guard.mark_arrived();
        true
    } else {
        guard.mark_cancelled();
        false
    }
}

struct PointwiseRunArgs<'a> {
    rt: &'a OverlayRuntime,
    source: &'a dyn RasterSource,
    fp: String,
    tile_key: TileKey,
    nodata_override: NodataOverride,
    cancel: &'a CancelToken,
    check_disk: bool,
    pin: Option<RemotePin>,
    guard: PointwiseFlightGuard,
}

fn scientific_u16_nodata_for_key(
    source: &dyn RasterSource,
    tile_key: &TileKey,
    nodata_override: NodataOverride,
) -> Option<u16> {
    if !tile_key.is_scientific_u16() {
        return None;
    }
    source
        .description()
        .scientific_r16u_nodata(tile_key.band, nodata_override)
        .flatten()
}

fn run_pointwise_job(args: PointwiseRunArgs<'_>) {
    let PointwiseRunArgs {
        rt,
        source,
        fp,
        tile_key,
        nodata_override,
        cancel,
        check_disk,
        pin: _pin,
        guard,
    } = args;
    if cancel.is_cancelled() {
        guard.mark_cancelled();
        return;
    }
    let sci_u16_nodata = scientific_u16_nodata_for_key(source, &tile_key, nodata_override);
    let disk_key = DiskTileKey::from_tile_key(fp, &tile_key);
    if check_disk
        && let Some(ref disk) = rt.disk_cache
        && let Some(tile) = load_cached_tile(disk, &disk_key, sci_u16_nodata)
    {
        let _ = deliver_pointwise_tile(rt, tile_key, tile, cancel, guard);
        return;
    }

    let Some(scope) = AutoStreamScope::enter(rt, cancel, source.is_remote() && _pin.is_none())
    else {
        guard.mark_offline();
        return;
    };
    let active_cancel = scope.cancel_token();

    let spec = tile_key.stream_spec();
    let ctx = rt.decode_context_with_nodata(active_cancel, nodata_override);
    match source.decode_pointwise_tile(spec, tile_key.level, tile_key.x, tile_key.y, &ctx) {
        Ok(mut tile) => {
            if active_cancel.is_cancelled() {
                if scope.cancelled_by_pause() {
                    guard.mark_offline();
                } else {
                    guard.mark_cancelled();
                }
                return;
            }
            let disk_enabled = rt.disk_cache.as_ref().is_some_and(|d| d.max_bytes() > 0);
            let mip0_for_disk = if disk_enabled && rt.tile_writer.is_some() {
                DecodedTile::try_with_valid_region(
                    tile.width(),
                    tile.height(),
                    tile.valid_w(),
                    tile.valid_h(),
                    tile.gutter(),
                    tile.format(),
                    tile.data().to_vec(),
                )
                .ok()
            } else {
                None
            };
            generate_stream_tile_mipmaps(&mut tile, spec, sci_u16_nodata);
            // Capture the source-scoped write token BEFORE GPU delivery so
            // reload/removal purges can still cancel queued disk writes under
            // SQLite's writer lock even after `guard.mark_arrived()` removes
            // this tile from `TileScheduler::in_flight`.
            let write_token = mip0_for_disk
                .as_ref()
                .map(|_| rt.write_token_for_source(tile_key.source));
            // Deliver to the GPU upload queue FIRST, then offload QOI/LZ4
            // encoding and batched SQLite commits to `veldmap-tile-write`.
            if deliver_pointwise_tile(rt, tile_key, tile, cancel, guard)
                && let (Some(writer), Some(mip0), Some((write_gen, source_cancel))) =
                    (&rt.tile_writer, mip0_for_disk, write_token)
            {
                writer.enqueue_mip0_tile(tile_key.source, disk_key, mip0, write_gen, source_cancel);
            }
        }
        Err(err) if err.is_cancelled() => {
            if scope.cancelled_by_pause() {
                guard.mark_offline();
            } else {
                guard.mark_cancelled();
            }
        }
        Err(RasterError::Io(ref io_err)) if io_err.is_offline() => {
            guard.mark_offline();
        }
        Err(err) => {
            tracing::warn!(
                source = ?tile_key.source,
                level = tile_key.level,
                x = tile_key.x,
                y = tile_key.y,
                error = %err,
                "Pointwise overlay tile decode failed"
            );
            guard.mark_failed(err.is_terminal());
        }
    }
}

fn plan_remote_tile_prefetch(
    rt: &OverlayRuntime,
    source: &dyn RasterSource,
    tile_key: TileKey,
    nodata_override: NodataOverride,
) -> Result<PrefetchPlan, RasterError> {
    let spec = tile_key.stream_spec();
    let mut plan = source.plan_pointwise_prefetch(
        spec,
        tile_key.level,
        &[(tile_key.x, tile_key.y)],
        &rt.budget,
    )?;
    if spec.format == PixelFormat::Rgba8UnormSrgb && source.needs_display_stretch(nodata_override) {
        plan.extend(source.plan_stretch_prefetch(nodata_override)?);
    }
    Ok(plan)
}

fn spawn_remote_pointwise_job(
    admitted: AdmittedTile,
    live: LiveRemoteHandle,
    fp: String,
    nodata_override: NodataOverride,
    net: Arc<NetContext>,
    runtime: &Arc<OverlayRuntime>,
) -> bool {
    let tile_key = admitted.key;
    let job_id = admitted.job_id;
    let cancel = admitted.cancel;
    let Some(prefetch_permit) = runtime.try_acquire_remote_prefetch() else {
        let _ = runtime.cancel_pointwise_in_flight(&tile_key, job_id);
        runtime.note_submit_backoff();
        return false;
    };
    let rt = Arc::clone(runtime);
    let guard = PointwiseFlightGuard::new(Arc::clone(runtime), tile_key, job_id);
    let handle = net.handle().clone();
    let disk_handle = handle.clone();
    handle.spawn(async move {
        let _prefetch_permit = prefetch_permit;
        if cancel.is_cancelled() {
            guard.mark_cancelled();
            return;
        }

        // 1. Fast path: check SQLite disk cache off the async worker thread.
        if let Some(disk) = rt.disk_cache.clone() {
            let disk_key = DiskTileKey::from_tile_key(fp.clone(), &tile_key);
            let sci_u16_nodata =
                scientific_u16_nodata_for_key(live.source().as_ref(), &tile_key, nodata_override);
            let cached = disk_handle
                .spawn_blocking(move || load_cached_tile(&disk, &disk_key, sci_u16_nodata))
                .await
                .ok()
                .flatten();
            if let Some(tile) = cached {
                let _ = deliver_pointwise_tile(&rt, tile_key, tile, &cancel, guard);
                return;
            }
        }

        if cancel.is_cancelled() {
            guard.mark_cancelled();
            return;
        }

        // 2. Plan and asynchronously prefetch/pin all needed remote blocks/objects
        //    with 1-retry STAC `401`/`403` URL refresh (halted immediately under
        //    Offline Mode or Pause / Metered while warm SQLite hits above still serve).
        let Some(scope) = AutoStreamScope::enter(&rt, &cancel, true) else {
            guard.mark_offline();
            return;
        };

        let (source, pin) =
            match prefetch_live_remote_with_retry(&live, &net, &rt, scope.cancel_token(), |src| {
                plan_remote_tile_prefetch(&rt, src, tile_key, nodata_override)
            })
            .await
            {
                Ok(pair) => pair,
                Err(LivePrefetchError::Cancelled) => {
                    if scope.cancelled_by_pause() {
                        guard.mark_offline();
                    } else {
                        guard.mark_cancelled();
                    }
                    return;
                }
                Err(LivePrefetchError::Offline) => {
                    guard.mark_offline();
                    return;
                }
                Err(LivePrefetchError::Plan(err)) => {
                    tracing::warn!(
                        source = ?tile_key.source,
                        level = tile_key.level,
                        x = tile_key.x,
                        y = tile_key.y,
                        error = %err,
                        "Remote raster prefetch planning failed"
                    );
                    guard.mark_failed(err.is_terminal());
                    return;
                }
                Err(LivePrefetchError::Io(err)) => {
                    tracing::warn!(
                        source = ?tile_key.source,
                        level = tile_key.level,
                        x = tile_key.x,
                        y = tile_key.y,
                        error = %err,
                        "Remote raster prefetch failed"
                    );
                    let terminal = matches!(err, veldmap_core::io::IoError::InvalidInput(_));
                    guard.mark_failed(terminal);
                    return;
                }
                Err(LivePrefetchError::Busy) => {
                    guard.mark_failed(false);
                    return;
                }
                Err(LivePrefetchError::Refresh(msg)) => {
                    tracing::warn!(
                        source = ?tile_key.source,
                        level = tile_key.level,
                        x = tile_key.x,
                        y = tile_key.y,
                        error = %msg,
                        "Remote raster STAC 401/403 refresh failed"
                    );
                    guard.mark_failed(false);
                    return;
                }
            };
        drop(scope);

        if cancel.is_cancelled() {
            guard.mark_cancelled();
            return;
        }

        // 3. Submit pure CPU decode (holding `RemotePin` so zero HTTP I/O
        //    occurs on `fast_pool`) with rejection cleanup.
        let job_rt = Arc::clone(&rt);
        let job_cancel = cancel.clone();
        let job = DecodeJob {
            key: DecodeJobKey::Tile(tile_key),
            priority: veldmap_core::tile::TilePriority::default(),
            queued_bytes: tile_spec_bytes(RASTER_TILE_SIZE, tile_key.stream_spec()),
            cancel,
            work: Box::new(move || {
                run_pointwise_job(PointwiseRunArgs {
                    rt: &job_rt,
                    source: source.as_ref(),
                    fp,
                    tile_key,
                    nodata_override,
                    cancel: &job_cancel,
                    check_disk: false,
                    pin,
                    guard,
                });
            }),
        };
        let _ = rt.try_submit_guarded(&rt.fast_pool, job, true, || {
            let _ = rt.cancel_pointwise_in_flight(&tile_key, job_id);
        });
    });
    true
}

fn submit_direct_pointwise_job(
    admitted: AdmittedTile,
    source: Arc<dyn RasterSource>,
    fp: String,
    nodata_override: NodataOverride,
    runtime: &Arc<OverlayRuntime>,
) -> bool {
    let tile_key = admitted.key;
    let job_id = admitted.job_id;
    let cancel = admitted.cancel;
    let rt = Arc::clone(runtime);
    let guard = PointwiseFlightGuard::new(Arc::clone(runtime), tile_key, job_id);
    // Preserve pool isolation (`docs/decisions.md` §5): a remote source
    // without an async prefetch handle still routes to `remote_pool`.
    let pool = runtime.pool_for_source(source.is_remote());
    let job = DecodeJob {
        key: DecodeJobKey::Tile(tile_key),
        priority: veldmap_core::tile::TilePriority::default(),
        queued_bytes: tile_spec_bytes(RASTER_TILE_SIZE, tile_key.stream_spec()),
        cancel: cancel.clone(),
        work: Box::new(move || {
            run_pointwise_job(PointwiseRunArgs {
                rt: &rt,
                source: source.as_ref(),
                fp,
                tile_key,
                nodata_override,
                cancel: &cancel,
                check_disk: true,
                pin: None,
                guard,
            });
        }),
    };

    runtime.try_submit_guarded(pool, job, true, || {
        let _ = runtime.cancel_pointwise_in_flight(&tile_key, job_id);
    })
}

/// Submit a single pointwise overlay decode job.
///
/// Local rasters submit directly to `fast_pool`. Remote rasters acquire a
/// bounded prefetch slot and spawn an async prefetch task on `NetContext` that
/// checks SQLite, plans + coalesces + pins required remote data into a
/// [`RemotePin`], and then submits the pure-CPU decode (capturing
/// `RemotePin`) onto `fast_pool`.
///
/// Returns `false` if the lane or remote prefetch window is saturated/closed so
/// the caller stops submitting this rung and backs off cleanly without spinning.
pub(super) fn submit_pointwise_job(
    admitted: AdmittedTile,
    source: Arc<dyn RasterSource>,
    live_remote: Option<LiveRemoteHandle>,
    fingerprint_hex: &str,
    nodata_override: NodataOverride,
    runtime: &Arc<OverlayRuntime>,
) -> bool {
    let fp = fingerprint_hex.to_owned();
    if source.is_remote()
        && let (Some(live), Some(net)) = (live_remote, runtime.net())
    {
        spawn_remote_pointwise_job(admitted, live, fp, nodata_override, net, runtime)
    } else {
        submit_direct_pointwise_job(admitted, source, fp, nodata_override, runtime)
    }
}
