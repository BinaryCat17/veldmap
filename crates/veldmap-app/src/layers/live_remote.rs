//! Interior-mutable live remote transport handle ([`LiveRemoteHandle`]) shared
//! between [`super::asset::RasterAsset`] and spawned background streaming jobs
//! (`jobs/pointwise.rs` and `jobs/band_stats.rs`).
//!
//! Uses [`veldmap_net::SingleflightTtlCache`] (zero-TTL singleflight) to
//! coalesce concurrent `401`/`403` STAC presigned-URL refreshes with
//! cancel-safe leader handoff: when a presigned/SAS token expires mid-session,
//! concurrent tile or band-stats tasks coalesce onto one STAC item refresh
//! (reusing `StacItemFlightCache`, `StacItemRefreshPolicy` origin-fencing, and
//! `validate_refreshed_asset_href` anti-hijack validation), reopen the COG IFD
//! strictly on `veldmap-remote-io` (`remote_pool`), validate identity and
//! layout via [`validate_refreshed_source_matches`], and atomically swap the
//! shared `(prefetcher, source)` pair so all subsequent tiles, stats, hover
//! probes, and Click-to-Inspect snapshots immediately use the fresh signed URL.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use veldmap_core::sync::{CancelToken, CancelledFuture, lock_unpoisoned};
use veldmap_net::{FlightError, NetContext, RangeOpenError, SingleflightTtlCache};
use veldmap_raster::{DecodeJob, DecodeJobKey, RasterSource};

use super::RemoteCogSourceSpec;
use super::opener::{open_remote_cog_source, validate_refreshed_source_matches};
use super::prefetch::RemotePrefetcher;
use super::remote_opener::{RemoteOpenError, RemoteRefreshContext, fetch_refreshed_prefetcher};
use super::runtime::OverlayRuntime;

#[inline]
fn read_unpoisoned<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[inline]
fn write_unpoisoned<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Consistent `(generation, prefetcher, source)` snapshot read atomically from
/// a [`LiveRemoteHandle`].
#[derive(Clone)]
pub(super) struct LiveRemoteTransport {
    pub(super) generation: u64,
    pub(super) prefetcher: RemotePrefetcher,
    pub(super) source: Arc<dyn RasterSource>,
}

/// Outcome error of [`LiveRemoteHandle::refresh_after_auth_failure`].
#[derive(Clone, Debug)]
pub(super) enum LiveRefreshError {
    Cancelled,
    Offline,
    /// `veldmap-remote-io` queue was saturated (`SubmitError::Full`); retry
    /// after `OverlayRuntime`'s submit backoff window without poisoning state.
    Busy,
    Failed(String),
}

struct LiveRemoteInner {
    transport: RwLock<LiveRemoteTransport>,
    refresh_remote: Option<RemoteCogSourceSpec>,
    flights: SingleflightTtlCache<u64, LiveRemoteTransport, LiveRefreshError>,
}

/// Cheaply cloneable interior-mutable transport cell owned by
/// [`super::asset::LayerOrigin::Remote`] and cloned into spawned pointwise and
/// band-stats streaming tasks.
#[derive(Clone)]
pub(super) struct LiveRemoteHandle {
    inner: Arc<LiveRemoteInner>,
}

impl LiveRemoteHandle {
    pub(super) fn new(
        prefetcher: RemotePrefetcher,
        source: Arc<dyn RasterSource>,
        refresh_remote: Option<RemoteCogSourceSpec>,
    ) -> Self {
        Self {
            inner: Arc::new(LiveRemoteInner {
                transport: RwLock::new(LiveRemoteTransport {
                    generation: 0,
                    prefetcher,
                    source,
                }),
                refresh_remote,
                flights: SingleflightTtlCache::with_config(1),
            }),
        }
    }

    /// Atomically snapshot the current `(generation, prefetcher, source)`
    /// transport triple under one read lock so `prefetcher` and `source` are
    /// always from the same refresh generation.
    pub(super) fn snapshot(&self) -> LiveRemoteTransport {
        read_unpoisoned(&self.inner.transport).clone()
    }

    /// Clone the currently active [`RasterSource`].
    pub(super) fn source(&self) -> Arc<dyn RasterSource> {
        Arc::clone(&read_unpoisoned(&self.inner.transport).source)
    }

    /// Whether this remote asset carries all three STAC refresh fields
    /// required for origin-fenced `401`/`403` URL refresh.
    pub(super) fn can_refresh(&self) -> bool {
        self.inner
            .refresh_remote
            .as_ref()
            .is_some_and(RemoteCogSourceSpec::can_refresh)
    }

    /// Perform (or coalesce onto) a single `401`/`403` STAC URL refresh and
    /// `remote_pool` COG reopen after a request on `failed_gen` failed with
    /// HTTP `401`/`403`.
    ///
    /// - If another task already advanced `generation > failed_gen`, returns
    ///   the fresh [`LiveRemoteTransport`] immediately without any HTTP or IFD
    ///   work.
    /// - Otherwise coalesces via [`SingleflightTtlCache`] (zero-TTL
    ///   singleflight with panic/cancel-safe leader handoff), validates that
    ///   the reopened COG preserves identity & layout, and atomically swaps
    ///   the shared [`LiveRemoteTransport`].
    pub(super) async fn refresh_after_auth_failure(
        &self,
        failed_gen: u64,
        net: &Arc<NetContext>,
        rt: &Arc<OverlayRuntime>,
        cancel: &CancelToken,
    ) -> Result<LiveRemoteTransport, LiveRefreshError> {
        let Some(remote) = self
            .inner
            .refresh_remote
            .as_ref()
            .filter(|r| r.can_refresh())
        else {
            return Err(LiveRefreshError::Failed(
                "remote asset has no STAC refresh metadata".to_owned(),
            ));
        };
        if cancel.is_cancelled() {
            return Err(LiveRefreshError::Cancelled);
        }
        let current = self.snapshot();
        if current.generation > failed_gen {
            return Ok(current);
        }

        match self
            .inner
            .flights
            .get_or_fetch(failed_gen, Duration::ZERO, cancel, || async {
                self.run_leader_refresh(failed_gen, remote, net, rt, cancel)
                    .await
                    .map_err(|err| match err {
                        LiveRefreshError::Cancelled => FlightError::Cancelled,
                        other => FlightError::inner(other),
                    })
            })
            .await
        {
            Ok(updated) => Ok((*updated).clone()),
            Err(FlightError::Cancelled) => Err(LiveRefreshError::Cancelled),
            Err(FlightError::Inner(err)) => Err((*err).clone()),
        }
    }

    async fn run_leader_refresh(
        &self,
        failed_gen: u64,
        remote: &RemoteCogSourceSpec,
        net: &Arc<NetContext>,
        rt: &Arc<OverlayRuntime>,
        cancel: &CancelToken,
    ) -> Result<LiveRemoteTransport, LiveRefreshError> {
        let current = self.snapshot();
        if current.generation > failed_gen {
            return Ok(current);
        }

        let ref_ctx = RemoteRefreshContext::from_source_spec(
            rt.workspace_epoch(),
            remote,
            rt.item_flight_cache(),
        )
        .map_err(LiveRefreshError::Failed)?;

        let new_prefetcher = match fetch_refreshed_prefetcher(net, &ref_ctx, cancel).await {
            Ok(p) => p,
            Err(RemoteOpenError::Range(RangeOpenError::Offline)) => {
                return Err(LiveRefreshError::Offline);
            }
            Err(err) if err.is_cancelled() || cancel.is_cancelled() => {
                return Err(LiveRefreshError::Cancelled);
            }
            Err(err) => return Err(LiveRefreshError::Failed(err.to_string())),
        };
        if cancel.is_cancelled() {
            return Err(LiveRefreshError::Cancelled);
        }

        // Open the COG IFD strictly on `veldmap-remote-io` (`remote_pool`) so
        // oversized IFDs can never block Tokio worker threads.
        let (oneshot_tx, oneshot_rx) = oneshot_pair(cancel);
        let open_id = rt.alloc_refresh_open_id();
        let job_rt = Arc::clone(rt);
        let job_cancel = cancel.clone();
        let external_bands = remote.external_bands.clone();
        let prefetcher_for_job = new_prefetcher.clone();
        let tx_slot = Arc::new(Mutex::new(Some(oneshot_tx)));
        let reject_tx = Arc::clone(&tx_slot);
        let job = DecodeJob {
            key: DecodeJobKey::Open(open_id),
            priority: veldmap_core::tile::TilePriority::default(),
            queued_bytes: 64 * 1024,
            cancel: cancel.clone(),
            work: Box::new(move || {
                let res = open_remote_cog_source(
                    &prefetcher_for_job,
                    &external_bands,
                    &job_rt.budget,
                    &job_cancel,
                )
                .map(|(source, _frame)| source)
                .map_err(|e| {
                    if job_cancel.is_cancelled() {
                        LiveRefreshError::Cancelled
                    } else {
                        LiveRefreshError::Failed(e.message)
                    }
                });
                if let Some(tx) = lock_unpoisoned(&tx_slot).take() {
                    tx.send(res);
                }
            }),
        };
        let _ = rt.try_submit_guarded_with_reason(&rt.remote_pool, job, true, move |is_full| {
            if let Some(tx) = lock_unpoisoned(&reject_tx).take() {
                let err = if is_full {
                    LiveRefreshError::Busy
                } else {
                    LiveRefreshError::Cancelled
                };
                tx.send(Err(err));
            }
        });

        let new_source = match oneshot_rx.await {
            Ok(Ok(source)) => source,
            Ok(Err(err)) | Err(err) => return Err(err),
        };

        let mut guard = write_unpoisoned(&self.inner.transport);
        if guard.generation > failed_gen {
            return Ok(guard.clone());
        }
        validate_refreshed_source_matches(guard.source.as_ref(), new_source.as_ref())
            .map_err(LiveRefreshError::Failed)?;
        let updated = LiveRemoteTransport {
            generation: guard.generation.saturating_add(1),
            prefetcher: new_prefetcher,
            source: new_source,
        };
        *guard = updated.clone();
        Ok(updated)
    }
}

struct OneshotState<T> {
    result: Option<T>,
    closed: bool,
    waker: Option<Waker>,
}

struct OneshotSender<T> {
    state: Arc<Mutex<OneshotState<T>>>,
    sent: bool,
}

impl<T> OneshotSender<T> {
    fn send(mut self, value: T) {
        self.sent = true;
        let waker = {
            let mut guard = lock_unpoisoned(&self.state);
            guard.result = Some(value);
            guard.waker.take()
        };
        if let Some(w) = waker {
            w.wake();
        }
    }
}

impl<T> Drop for OneshotSender<T> {
    fn drop(&mut self) {
        if self.sent {
            return;
        }
        let waker = {
            let mut guard = lock_unpoisoned(&self.state);
            guard.closed = true;
            guard.waker.take()
        };
        if let Some(w) = waker {
            w.wake();
        }
    }
}

struct OneshotReceiver<T> {
    state: Arc<Mutex<OneshotState<T>>>,
    cancel: CancelToken,
    cancelled: CancelledFuture,
}

impl<T> Future for OneshotReceiver<T> {
    type Output = Result<T, LiveRefreshError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if let Some(val) = lock_unpoisoned(&self.state).result.take() {
            return Poll::Ready(Ok(val));
        }
        // Check caller cancellation strictly BEFORE `guard.closed` so a
        // cancelled `DecodeJob` pruned by `DecodePool` returns `Cancelled`
        // (triggering clean `SingleflightTtlCache` leader handoff) rather than
        // broadcasting `Failed` to waiting active followers.
        if self.cancel.is_cancelled() || Pin::new(&mut self.cancelled).poll(cx).is_ready() {
            return Poll::Ready(Err(LiveRefreshError::Cancelled));
        }
        let mut guard = lock_unpoisoned(&self.state);
        if let Some(val) = guard.result.take() {
            return Poll::Ready(Ok(val));
        }
        if self.cancel.is_cancelled() {
            return Poll::Ready(Err(LiveRefreshError::Cancelled));
        }
        if guard.closed {
            return Poll::Ready(Err(LiveRefreshError::Failed(
                "remote I/O pool dropped refresh reopen job".to_owned(),
            )));
        }
        guard.waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

impl<T> Drop for OneshotReceiver<T> {
    fn drop(&mut self) {
        lock_unpoisoned(&self.state).waker = None;
    }
}

fn oneshot_pair<T>(cancel: &CancelToken) -> (OneshotSender<T>, OneshotReceiver<T>) {
    let state = Arc::new(Mutex::new(OneshotState {
        result: None,
        closed: false,
        waker: None,
    }));
    (
        OneshotSender {
            state: Arc::clone(&state),
            sent: false,
        },
        OneshotReceiver {
            state,
            cancel: cancel.clone(),
            cancelled: cancel.cancelled(),
        },
    )
}
