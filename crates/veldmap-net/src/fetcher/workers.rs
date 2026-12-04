//! Per-tile disk lookup, HTTP fetch, decode-submission backpressure, and
//! failure-recording workers for [`crate::LiveTilePipeline`].

use std::sync::Arc;
use std::time::{Duration, Instant};

use veldmap_core::sync::{CancelGuard, CancelToken};
use veldmap_core::tile::{TileKey, TilePriority};

use crate::basemap::LiveBasemapSpec;
use crate::{DecodeCompletion, DecodeFailure, DecodeRequest};

use super::PipelineContext;
use super::disk::{DiskCacheGate, DiskReadOutcome};
use super::download::{
    FetchFailure, FetchOutcome, TransientFetchError, TransientKind, download_capped,
};
use super::guards::{DiskSlotGuard, InFlightGuard, PermitGuard};
use super::state::{
    PipelineState, TileTarget, TransientBackoffParams, Transition, transient_backoff_delay,
};

/// Guarded disk-cache lookup task handed from the dispatcher to
/// [`run_disk_lookup`].
pub(super) struct DiskTask {
    pub(super) target: TileTarget,
    pub(super) guard: InFlightGuard,
    pub(super) disk_slot: DiskSlotGuard,
}

/// Guarded HTTP fetch task handed from the dispatcher to [`run_http_fetch`].
pub(super) struct HttpTask {
    pub(super) target: TileTarget,
    pub(super) host: String,
    pub(super) guard: InFlightGuard,
    pub(super) permit_guard: PermitGuard,
    pub(super) _pause_guard: Option<CancelGuard>,
}

/// Short silent cooldown before re-attempting a tile whose decode submission
/// was rejected or evicted under CPU decode-pool backpressure.
const DECODE_BACKPRESSURE_BACKOFF: Duration = Duration::from_millis(50);

/// Non-aborted decode outcome returned by [`submit_and_await_decode`].
enum DecodeOutcome {
    Ok,
    InvalidPayload(String),
}

fn finish_with_wakeup(
    ctx: &PipelineContext,
    guard: InFlightGuard,
    f: impl FnOnce(&mut PipelineState, TileKey, u64) -> Transition,
) {
    if guard.finish(f).should_wakeup() {
        (ctx.wakeup)();
    }
}

fn schedule_decode_backpressure(guard: InFlightGuard, retry_disk: bool) {
    let now = Instant::now();
    guard.finish(|st, key, generation| {
        st.schedule_decode_backpressure(
            key,
            generation,
            DECODE_BACKPRESSURE_BACKOFF,
            retry_disk,
            now,
        )
    });
}

/// Submit encoded tile bytes to the injected [`crate::TileDecodeExecutor`] and
/// await its [`DecodeCompletion`] inside the owning Tokio task.
///
/// Rejections, post-acceptance queue evictions, or decoder panics all route to
/// [`schedule_decode_backpressure`] unless cancelled/shutting down.
struct DecodeJobSubmit {
    key: TileKey,
    priority: TilePriority,
    bytes: Arc<[u8]>,
    premultiplied_alpha: bool,
    retry_disk: bool,
}

/// Submit encoded tile bytes to the injected [`crate::TileDecodeExecutor`] and
/// await its [`DecodeCompletion`] inside the owning Tokio task.
///
/// Rejections, post-acceptance queue evictions, or decoder panics all route to
/// [`schedule_decode_backpressure`] unless cancelled/shutting down.
async fn submit_and_await_decode(
    ctx: &PipelineContext,
    submit: DecodeJobSubmit,
    cancel: &CancelToken,
    guard: InFlightGuard,
) -> Option<(InFlightGuard, DecodeOutcome)> {
    let retry_disk = submit.retry_disk;
    let (on_decoded, rx) = DecodeCompletion::channel();
    let req = DecodeRequest {
        key: submit.key,
        priority: submit.priority,
        bytes: submit.bytes,
        premultiplied_alpha: submit.premultiplied_alpha,
        cancel: cancel.clone(),
        on_decoded,
    };

    if !ctx.decoder.submit(req) {
        if !cancel.is_cancelled() {
            schedule_decode_backpressure(guard, retry_disk);
        } else if !retry_disk && !ctx.shared.shutdown.is_cancelled() {
            guard.finish(|st, key, generation| st.requeue_offline_http(key, generation));
        }
        return None;
    }

    let outcome = tokio::select! {
        _ = cancel.cancelled() => {
            if !retry_disk && !ctx.shared.shutdown.is_cancelled() {
                guard.finish(|st, key, generation| st.requeue_offline_http(key, generation));
            }
            return None;
        }
        res = rx.recv() => res,
    };

    match outcome {
        Ok(()) => Some((guard, DecodeOutcome::Ok)),
        Err(DecodeFailure::InvalidPayload(msg)) => {
            Some((guard, DecodeOutcome::InvalidPayload(msg)))
        }
        Err(DecodeFailure::Aborted) => {
            if !cancel.is_cancelled() {
                schedule_decode_backpressure(guard, retry_disk);
            } else if !retry_disk && !ctx.shared.shutdown.is_cancelled() {
                guard.finish(|st, key, generation| st.requeue_offline_http(key, generation));
            }
            None
        }
    }
}

fn promote_to_http(cancel: &CancelToken, guard: InFlightGuard) {
    let can_requeue = !cancel.is_cancelled();
    guard.finish(|st, key, generation| st.promote_disk_miss_to_http(key, generation, can_requeue));
}

pub(super) async fn run_disk_lookup(
    ctx: Arc<PipelineContext>,
    gate: DiskCacheGate,
    task: DiskTask,
) {
    let DiskTask {
        target:
            TileTarget {
                key,
                id,
                priority,
                spec,
                cancel,
            },
        guard,
        disk_slot,
    } = task;
    if cancel.is_cancelled() {
        return;
    }

    // Move `disk_slot` into `gate.get` so the concurrency slot stays held until
    // the blocking SQLite read returns even if `cancel` fires mid-read.
    let read_outcome = gate.get(&spec, id, &cancel, disk_slot).await;

    match read_outcome {
        DiskReadOutcome::Cancelled => {}
        DiskReadOutcome::Hit(bytes, lease) => {
            let premul = spec.premultiplied_alpha() || key.decode_rev != 0;
            let Some((guard, outcome)) = submit_and_await_decode(
                &ctx,
                DecodeJobSubmit {
                    key,
                    priority,
                    bytes: Arc::from(bytes),
                    premultiplied_alpha: premul,
                    retry_disk: true,
                },
                &cancel,
                guard,
            )
            .await
            else {
                return;
            };
            match outcome {
                DecodeOutcome::Ok => {
                    gate.touch_async(lease, &ctx.shared.shutdown);
                    guard.finish(|st, key, generation| st.mark_completed(key, generation, true));
                }
                DecodeOutcome::InvalidPayload(err) => {
                    tracing::debug!(
                        ?key,
                        error = %err,
                        "Cached disk tile failed decode; deleting corrupt entry and falling back to HTTP"
                    );
                    gate.delete_corrupt(lease, key, &cancel).await;
                    promote_to_http(&cancel, guard);
                }
            }
        }
        DiskReadOutcome::Miss => promote_to_http(&cancel, guard),
        DiskReadOutcome::Error(err) => {
            tracing::debug!(?key, error = %err, "Disk cache lookup failed; falling back to HTTP");
            promote_to_http(&cancel, guard);
        }
    }
}

async fn handle_http_payload(
    ctx: &PipelineContext,
    target: &TileTarget,
    bytes: Vec<u8>,
    guard: InFlightGuard,
) {
    let shared_bytes: Arc<[u8]> = Arc::from(bytes);
    let bytes_for_cache = Arc::clone(&shared_bytes);
    let premul = target.spec.premultiplied_alpha() || target.key.decode_rev != 0;
    let Some((guard, outcome)) = submit_and_await_decode(
        ctx,
        DecodeJobSubmit {
            key: target.key,
            priority: target.priority,
            bytes: shared_bytes,
            premultiplied_alpha: premul,
            retry_disk: false,
        },
        &target.cancel,
        guard,
    )
    .await
    else {
        return;
    };
    match outcome {
        DecodeOutcome::Ok => {
            let transition =
                guard.finish(|st, key, generation| st.mark_completed(key, generation, false));
            if transition.is_applied()
                && let Some(gate) = &ctx.disk_cache
            {
                gate.persist_async(
                    Arc::clone(&target.spec),
                    target.key,
                    target.id,
                    bytes_for_cache,
                    ctx.shared.shutdown.clone(),
                );
            }
        }
        DecodeOutcome::InvalidPayload(err) => {
            let safe_msg = target.spec.redact_secrets(&err);
            record_terminal_failure(ctx, &target.cancel, guard, Some(safe_msg));
        }
    }
}

fn handle_http_transient_failure(
    ctx: &PipelineContext,
    spec: &LiveBasemapSpec,
    host: &str,
    key: TileKey,
    cancel: &CancelToken,
    guard: InFlightGuard,
    err: TransientFetchError,
) {
    if cancel.is_cancelled() {
        return;
    }
    let safe_msg = spec.redact_secrets(&err.msg);
    let (offline, rate_limited, retry_after) = match err.kind {
        TransientKind::Network { offline } => (offline, false, None),
        TransientKind::ServerError => (false, false, None),
        TransientKind::RateLimited { retry_after } => (false, true, retry_after),
    };
    let now = Instant::now();
    let mut applied_delay = None;
    finish_with_wakeup(ctx, guard, |st, key, generation| {
        let (tr, scheduled) = st.mark_transient_backoff(
            key,
            generation,
            TransientBackoffParams {
                now,
                base_backoff: ctx.transient_retry_backoff,
                max_backoff: ctx.max_transient_retry_backoff,
                retry_after,
                offline,
                error_msg: Some(safe_msg.clone()),
            },
        );
        // Record host cooldown atomically under `state -> host_limiters` lock
        // order and only if this task still belongs to the active source &
        // generation, preventing a cancelled/stale task from poisoning a newly
        // switched basemap that shares the same host.
        if let Some(scheduled) = scheduled {
            applied_delay = Some(scheduled.delay);
            if tr.is_applied() && rate_limited {
                if let Some(ra) = retry_after {
                    ctx.shared.host_limiters.record_cooldown(host, now + ra);
                } else {
                    let (eff_attempt, host_delay, _) = ctx
                        .shared
                        .host_limiters
                        .record_rate_limit_backoff(host, now, scheduled.attempt, |attempt| {
                            transient_backoff_delay(
                                ctx.transient_retry_backoff,
                                ctx.max_transient_retry_backoff,
                                attempt,
                            )
                        });
                    if let Some(extended) =
                        st.extend_transient_backoff(key, now, eff_attempt, host_delay)
                    {
                        applied_delay = Some(extended);
                    }
                }
            }
        }
        tr
    });
    if let Some(delay) = applied_delay {
        tracing::debug!(
            ?key,
            offline,
            delay_ms = delay.as_millis(),
            error = %safe_msg,
            "Transient HTTP tile failure"
        );
    }
}

pub(super) async fn run_http_fetch(ctx: Arc<PipelineContext>, task: HttpTask) {
    let HttpTask {
        target,
        host,
        guard,
        permit_guard,
        _pause_guard,
    } = task;

    if target.cancel.is_cancelled() {
        drop(permit_guard);
        if !ctx.shared.shutdown.is_cancelled() {
            // `requeue_offline_http` is generation- and wanted-checked: stale
            // cancellations from `reconcile_wanted`/`set_active_specs` return
            // `Stale` while Offline-cancelled wanted tiles requeue cleanly even
            // across rapid Online -> Offline -> Online toggles.
            guard.finish(|st, key, generation| st.requeue_offline_http(key, generation));
        }
        return;
    }

    // Expand full tile URL outside `PipelineState`'s mutex.
    let url = match target.spec.resolve_url(target.id) {
        Ok(url) => url,
        Err(err) => {
            drop(permit_guard);
            let safe_msg = target.spec.redact_secrets(&err.to_string());
            record_terminal_failure(&ctx, &target.cancel, guard, Some(safe_msg));
            return;
        }
    };

    let fetch_res = download_capped(
        &ctx.client,
        &url,
        ctx.max_tile_bytes,
        &target.cancel,
        Some(ctx.received_bytes.as_ref()),
    )
    .await;

    // Release the per-host HTTP permit BEFORE submitting CPU decode / disk put.
    drop(permit_guard);

    if target.cancel.is_cancelled() {
        if !ctx.shared.shutdown.is_cancelled() {
            guard.finish(|st, key, generation| st.requeue_offline_http(key, generation));
        }
        return;
    }

    match fetch_res {
        Ok(FetchOutcome::Payload(bytes)) => {
            ctx.shared.host_limiters.record_success(&host);
            handle_http_payload(&ctx, &target, bytes, guard).await;
        }
        Ok(FetchOutcome::Empty204) => {
            ctx.shared.host_limiters.record_success(&host);
            // Valid empty/nodata tile: suppress infinite refetch without
            // bumping `failed_count` or displaying an error badge.
            finish_with_wakeup(&ctx, guard, |st, key, generation| {
                st.mark_empty_204(key, generation)
            });
        }
        Ok(FetchOutcome::Cancelled) => {}
        Err(FetchFailure::Terminal(msg)) => {
            let safe_msg = target.spec.redact_secrets(&msg);
            tracing::debug!(key = ?target.key, error = %safe_msg, "Terminal HTTP tile failure");
            record_terminal_failure(&ctx, &target.cancel, guard, Some(safe_msg));
        }
        Err(FetchFailure::Transient(err)) => {
            handle_http_transient_failure(
                &ctx,
                &target.spec,
                &host,
                target.key,
                &target.cancel,
                guard,
                err,
            );
        }
    }
}

fn record_terminal_failure(
    ctx: &PipelineContext,
    cancel: &CancelToken,
    guard: InFlightGuard,
    error_msg: Option<String>,
) {
    if cancel.is_cancelled() {
        return;
    }
    finish_with_wakeup(ctx, guard, |st, key, generation| {
        st.mark_terminal_failure(key, generation, error_msg)
    });
}
