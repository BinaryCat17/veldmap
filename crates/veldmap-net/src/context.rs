//! Shared asynchronous networking runtime (`NetContext`) owning the multi-thread
//! Tokio runtime, split identity/gzip HTTP clients, host-scoped concurrency and
//! cooldown limiters, the bounded 64 KiB HTTP Range LRU block pool, and the
//! upfront pinned-prefetch memory permit tracker.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use veldmap_core::budget::MemoryBudget;
use veldmap_core::sync::{CancelGuard, CancelToken, lock_unpoisoned};

use crate::NetError;
use crate::catalog::{CatalogCell, CatalogProvider, CatalogTickPage, YearMonth};
use crate::geocode::{GeocodeConfig, GeocodeError, GeocodeResult, GeocoderClient};
use crate::http::{HttpClientConfig, build_http_client, default_user_agent, link_cancel_token};
use crate::limiter::HostLimiters;
use crate::range::{PrefetchBudget, RangeBlockPool};
use crate::stac::{StacError, StacItem};

/// Shared runtime online/offline network gate owned by [`NetContext`] and
/// cloned as `Arc<NetworkGate>` into [`crate::LiveTilePipeline`],
/// [`crate::HttpRangeSource`], and
/// [`crate::StacClient`] without extending `tokio::runtime::Runtime` lifetimes.
///
/// Flipping [`Self::set_offline`] to `true` sets the atomic offline flag and
/// cancels the active `online_token` immediately, aborting all in-flight HTTP
/// jobs while leaving disk-cache and RAM-cache reads unaffected. Flipping back
/// to `false` installs a fresh child of `shutdown`.
pub(crate) struct NetworkGate {
    offline: AtomicBool,
    shutdown: CancelToken,
    online_token: Mutex<CancelToken>,
}

impl NetworkGate {
    pub(crate) fn new(shutdown: CancelToken) -> Self {
        let online_token = shutdown.child_token();
        Self {
            offline: AtomicBool::new(false),
            shutdown,
            online_token: Mutex::new(online_token),
        }
    }

    pub(crate) fn is_offline(&self) -> bool {
        self.offline.load(Ordering::Acquire)
    }

    /// Update the runtime offline gate, returning `true` if the state changed.
    pub(crate) fn set_offline(&self, offline: bool) -> bool {
        let to_cancel = {
            let mut token_guard = lock_unpoisoned(&self.online_token);
            let prev = self.offline.swap(offline, Ordering::AcqRel);
            if prev == offline {
                return false;
            }
            if offline {
                Some(token_guard.clone())
            } else {
                *token_guard = self.shutdown.child_token();
                None
            }
        };
        if let Some(tok) = to_cancel {
            tok.cancel();
        }
        true
    }

    /// Atomically snapshot the active online [`CancelToken`] iff currently
    /// online, eliminating TOCTOU races between checking `is_offline()` and
    /// cloning `online_token`.
    pub(crate) fn snapshot_online_token(&self) -> Option<CancelToken> {
        let token_guard = lock_unpoisoned(&self.online_token);
        if self.offline.load(Ordering::Acquire) {
            None
        } else {
            Some(token_guard.clone())
        }
    }

    /// Return whether an aborted operation tied to `online_token` was caused
    /// by Offline Mode (including rapid Online -> Offline -> Online toggles)
    /// rather than caller cancellation or [`NetContext`] shutdown.
    pub(crate) fn is_offline_abort(
        &self,
        online_token: &CancelToken,
        caller_cancel: Option<&CancelToken>,
    ) -> bool {
        (online_token.is_cancelled() || self.is_offline())
            && !self.shutdown.is_cancelled()
            && !caller_cancel.is_some_and(CancelToken::is_cancelled)
    }

    /// Verify online status, link `cancel` to the active online
    /// [`CancelToken`], and return an [`OnlineScope`] whose lifetime keeps the
    /// cancellation link armed and classifies subsequent aborts as offline vs.
    /// cancelled.
    pub(crate) fn enter_online<'a>(
        &'a self,
        cancel: &'a CancelToken,
    ) -> Result<OnlineScope<'a>, OnlineGateError> {
        if cancel.is_cancelled() || self.shutdown.is_cancelled() {
            return Err(OnlineGateError::Cancelled);
        }
        let Some(online_token) = self.snapshot_online_token() else {
            return Err(OnlineGateError::Offline);
        };
        let (linked_cancel, cancel_guard) = link_cancel_token(&online_token, cancel);
        if linked_cancel.is_cancelled() {
            return Err(if self.is_offline_abort(&online_token, Some(cancel)) {
                OnlineGateError::Offline
            } else {
                OnlineGateError::Cancelled
            });
        }
        Ok(OnlineScope {
            gate: self,
            caller_cancel: cancel,
            online_token,
            linked_cancel,
            _cancel_guard: cancel_guard,
        })
    }
}

/// Rejection returned by [`NetworkGate::enter_online`] when outgoing HTTP
/// requests are currently disabled or cancelled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OnlineGateError {
    Cancelled,
    Offline,
}

/// Active online-gate lease linking the current online [`CancelToken`] with a
/// caller [`CancelToken`], automatically unregistering the link guard on drop.
pub(crate) struct OnlineScope<'a> {
    gate: &'a NetworkGate,
    caller_cancel: &'a CancelToken,
    online_token: CancelToken,
    linked_cancel: CancelToken,
    _cancel_guard: CancelGuard,
}

impl OnlineScope<'_> {
    /// Combined [`CancelToken`] cancelling on caller cancel, offline toggle,
    /// or [`NetContext`] shutdown.
    pub(crate) fn cancel_token(&self) -> &CancelToken {
        &self.linked_cancel
    }

    /// Return `true` when an aborted operation should be reported as
    /// [`OnlineGateError::Offline`] rather than [`OnlineGateError::Cancelled`].
    pub(crate) fn is_offline_abort(&self) -> bool {
        self.gate
            .is_offline_abort(&self.online_token, Some(self.caller_cancel))
    }
}

/// Default maximum concurrent HTTP requests per remote host.
const DEFAULT_MAX_CONCURRENT_PER_HOST: usize = 6;

/// Default Tokio worker thread count for shared network I/O (minimum 2 so
/// concurrent basemap, COG range, and STAC streams never serialize on 1 core).
const DEFAULT_RUNTIME_WORKER_THREADS: usize = 2;

/// Configuration for [`NetContext`].
#[derive(Clone, Debug)]
pub struct NetConfig {
    pub user_agent: String,
    pub worker_threads: usize,
    pub max_concurrent_per_host: usize,
    pub connect_timeout: Duration,
    pub read_timeout: Duration,
    pub range_block_pool_bytes: usize,
    pub remote_prefetch_bytes: usize,
}

impl NetConfig {
    /// Construct a [`NetConfig`] scaled to the host's [`MemoryBudget`].
    pub fn from_budget(budget: &MemoryBudget) -> Self {
        Self {
            range_block_pool_bytes: budget.range_block_pool_bytes,
            remote_prefetch_bytes: budget.remote_prefetch_bytes,
            ..Self::default()
        }
    }
}

impl Default for NetConfig {
    fn default() -> Self {
        let budget = MemoryBudget::default();
        Self {
            user_agent: default_user_agent(),
            worker_threads: DEFAULT_RUNTIME_WORKER_THREADS,
            max_concurrent_per_host: DEFAULT_MAX_CONCURRENT_PER_HOST,
            connect_timeout: Duration::from_secs(10),
            read_timeout: Duration::from_secs(20),
            range_block_pool_bytes: budget.range_block_pool_bytes,
            remote_prefetch_bytes: budget.remote_prefetch_bytes,
        }
    }
}

/// Shared networking context owned by the application and injected into
/// [`crate::LiveTilePipeline`], [`crate::HttpRangeSource`], and STAC clients.
pub struct NetContext {
    runtime: Mutex<Option<tokio::runtime::Runtime>>,
    handle: tokio::runtime::Handle,
    shutdown: CancelToken,
    network_gate: Arc<NetworkGate>,
    host_limiters: Arc<HostLimiters>,
    range_client: reqwest::Client,
    range_auth_client: reqwest::Client,
    api_client: reqwest::Client,
    api_auth_client: reqwest::Client,
    range_pool: Arc<RangeBlockPool>,
    prefetch_budget: Arc<PrefetchBudget>,
    next_instance_id: AtomicU64,
    received_bytes: Arc<AtomicU64>,
}

impl NetContext {
    /// Initialize a shared [`NetContext`] with a multi-thread Tokio runtime,
    /// non-decompressing range/tile clients, gzip-capable JSON API clients
    /// (with same-origin redirect guards when custom auth headers are sent),
    /// shared per-host limiters, and bounded range block / prefetch pools.
    pub fn new(config: NetConfig) -> Result<Self, NetError> {
        let build_client = |enable_gzip, same_origin_redirects| {
            build_http_client(&HttpClientConfig {
                user_agent: &config.user_agent,
                connect_timeout: config.connect_timeout,
                read_timeout: config.read_timeout,
                max_concurrent_per_host: config.max_concurrent_per_host,
                enable_gzip,
                same_origin_redirects,
            })
        };
        let range_client = build_client(false, false)?;
        let range_auth_client = build_client(false, true)?;
        let api_client = build_client(true, false)?;
        let api_auth_client = build_client(true, true)?;

        let workers = config.worker_threads.max(DEFAULT_RUNTIME_WORKER_THREADS);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(workers)
            .thread_name("veldmap-net")
            .enable_all()
            .build()?;
        let handle = runtime.handle().clone();

        let shutdown = CancelToken::new();
        let network_gate = Arc::new(NetworkGate::new(shutdown.clone()));

        Ok(Self {
            runtime: Mutex::new(Some(runtime)),
            handle,
            shutdown,
            network_gate,
            host_limiters: Arc::new(HostLimiters::new(config.max_concurrent_per_host)),
            range_client,
            range_auth_client,
            api_client,
            api_auth_client,
            range_pool: Arc::new(RangeBlockPool::new(config.range_block_pool_bytes)),
            prefetch_budget: Arc::new(PrefetchBudget::new(config.remote_prefetch_bytes)),
            next_instance_id: AtomicU64::new(1),
            received_bytes: Arc::new(AtomicU64::new(0)),
        })
    }

    /// Return whether runtime Offline Mode is currently gating outgoing HTTP
    /// requests on this [`NetContext`].
    pub fn is_offline(&self) -> bool {
        self.network_gate.is_offline()
    }

    /// Toggle runtime Offline Mode on this [`NetContext`].
    ///
    /// Transitioning Online → Offline flips the atomic network gate and
    /// immediately cancels all in-flight HTTP requests while preserving warm
    /// SQLite/RAM caches. Transitioning Offline → Online re-enables outgoing
    /// HTTP requests cleanly. Returns `true` if the offline state changed.
    pub fn set_offline(&self, offline: bool) -> bool {
        self.network_gate.set_offline(offline)
    }

    /// Clone the shared runtime [`NetworkGate`].
    pub(crate) fn network_gate(&self) -> Arc<NetworkGate> {
        Arc::clone(&self.network_gate)
    }

    /// Enter an online-gated scope for `cancel` backed by this context's
    /// shared [`NetworkGate`].
    pub(crate) fn enter_online<'a>(
        &'a self,
        cancel: &'a CancelToken,
    ) -> Result<OnlineScope<'a>, OnlineGateError> {
        self.network_gate.enter_online(cancel)
    }

    /// Borrow the Tokio runtime [`tokio::runtime::Handle`] for spawning async tasks.
    pub fn handle(&self) -> &tokio::runtime::Handle {
        &self.handle
    }

    /// Spawn a Tier-1 catalog month-tick discovery future on this context's
    /// Tokio runtime, delivering the result to `on_done` without retaining
    /// `Arc<NetContext>` inside the spawned task.
    pub fn spawn_catalog_discover(
        &self,
        provider: Arc<dyn CatalogProvider>,
        cell: CatalogCell,
        month: YearMonth,
        cancel: CancelToken,
        on_done: impl FnOnce(Result<Arc<CatalogTickPage>, StacError>) + Send + 'static,
    ) {
        let shutdown = self.shutdown.clone();
        self.handle.spawn(async move {
            let (linked, _guard) = link_cancel_token(&shutdown, &cancel);
            let result = provider.discover_month_ticks(cell, month, &linked).await;
            on_done(result);
        });
    }

    /// Spawn a Tier-2 batched item hydration future on this context's Tokio
    /// runtime, delivering the result to `on_done` without retaining
    /// `Arc<NetContext>` inside the spawned task.
    pub fn spawn_catalog_hydrate(
        &self,
        provider: Arc<dyn CatalogProvider>,
        item_ids: Vec<String>,
        cancel: CancelToken,
        on_done: impl FnOnce(Result<Vec<StacItem>, StacError>) + Send + 'static,
    ) {
        let shutdown = self.shutdown.clone();
        self.handle.spawn(async move {
            let (linked, _guard) = link_cancel_token(&shutdown, &cancel);
            let result = provider.hydrate_items(&item_ids, &linked).await;
            on_done(result);
        });
    }

    /// Execute a Tier-1 catalog month-tick discovery synchronously on a
    /// non-Tokio worker thread via `Handle::block_on`.
    pub fn discover_catalog_blocking(
        &self,
        provider: &dyn CatalogProvider,
        cell: CatalogCell,
        month: YearMonth,
        cancel: &CancelToken,
    ) -> Result<Arc<CatalogTickPage>, StacError> {
        let (linked, _guard) = link_cancel_token(&self.shutdown, cancel);
        self.handle
            .block_on(provider.discover_month_ticks(cell, month, &linked))
    }

    /// Execute a Tier-2 batched item hydration synchronously on a non-Tokio
    /// worker thread via `Handle::block_on`.
    pub fn hydrate_catalog_blocking(
        &self,
        provider: &dyn CatalogProvider,
        item_ids: &[String],
        cancel: &CancelToken,
    ) -> Result<Vec<StacItem>, StacError> {
        let (linked, _guard) = link_cancel_token(&self.shutdown, cancel);
        self.handle
            .block_on(provider.hydrate_items(item_ids, &linked))
    }

    /// Spawn a single opt-in Enter-only online geocode lookup on this context's
    /// Tokio runtime, delivering the result to `on_done` without retaining
    /// `Arc<NetContext>` inside the spawned task.
    pub fn spawn_geocode(
        &self,
        client: GeocoderClient,
        config: GeocodeConfig,
        query: String,
        cancel: CancelToken,
        on_done: impl FnOnce(Result<Vec<GeocodeResult>, GeocodeError>) + Send + 'static,
    ) {
        let shutdown = self.shutdown.clone();
        self.handle.spawn(async move {
            let (linked, _guard) = link_cancel_token(&shutdown, &cancel);
            let result = client.search(&config, &query, &linked).await;
            on_done(result);
        });
    }

    /// Borrow the root shutdown [`CancelToken`] for all network subsystems.
    pub fn shutdown_token(&self) -> &CancelToken {
        &self.shutdown
    }

    /// Borrow the non-decompressing HTTP client used by HTTP Range reads and
    /// pre-compressed map tiles.
    pub(crate) fn range_client(&self) -> &reqwest::Client {
        &self.range_client
    }

    /// Borrow the non-decompressing HTTP client appropriate for requests with or
    /// without custom auth headers (custom-header requests forbid cross-origin
    /// redirects so secrets never leak to third-party origins).
    pub(crate) fn range_client_for(&self, has_custom_headers: bool) -> &reqwest::Client {
        if has_custom_headers {
            &self.range_auth_client
        } else {
            &self.range_client
        }
    }

    /// Borrow the gzip-capable HTTP client used by JSON metadata / STAC APIs.
    pub(crate) fn api_client(&self) -> &reqwest::Client {
        &self.api_client
    }

    /// Borrow the same-origin-redirect-guarded gzip HTTP client used by STAC
    /// requests carrying custom auth headers.
    pub(crate) fn api_auth_client(&self) -> &reqwest::Client {
        &self.api_auth_client
    }

    /// Clone the shared per-host concurrency and cooldown limiters.
    pub(crate) fn host_limiters(&self) -> Arc<HostLimiters> {
        Arc::clone(&self.host_limiters)
    }

    /// Clone the shared 64 KiB O(1) LRU HTTP Range block pool.
    pub(crate) fn range_pool(&self) -> Arc<RangeBlockPool> {
        Arc::clone(&self.range_pool)
    }

    /// Clone the shared upfront pinned-prefetch memory permit tracker.
    pub(crate) fn prefetch_budget(&self) -> Arc<PrefetchBudget> {
        Arc::clone(&self.prefetch_budget)
    }

    /// Maximum cumulative byte budget for pinned remote HTTP Range prefetches
    /// across this [`NetContext`] (`>= RANGE_BLOCK_SIZE`).
    pub fn prefetch_budget_cap_bytes(&self) -> usize {
        self.prefetch_budget.cap_bytes()
    }

    /// Total HTTP response body bytes received across all pipelines, range
    /// readers, and STAC/catalog requests on this [`NetContext`] during the
    /// current session.
    pub fn received_bytes(&self) -> u64 {
        self.received_bytes.load(Ordering::Relaxed)
    }

    /// Reset the session received-bytes counter to `0`.
    pub fn reset_received_bytes(&self) {
        self.received_bytes.store(0, Ordering::Relaxed);
    }

    /// Clone the shared atomic received-bytes counter for internal workers.
    pub(crate) fn received_bytes_counter(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.received_bytes)
    }

    /// Allocate a process-unique instance ID for isolating weak/missing-ETag
    /// sources inside the shared [`RangeBlockPool`].
    pub(crate) fn alloc_source_instance_id(&self) -> u64 {
        self.next_instance_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Signal global cancellation across all live pipelines, range readers,
    /// and STAC requests sharing this context (Phase 1 of shutdown).
    pub fn signal_shutdown(&self) {
        self.shutdown.cancel();
    }

    /// Cancel all work and shut down the Tokio runtime cleanly with a bounded
    /// timeout (called after worker pools depending on `NetContext` have been
    /// joined).
    pub fn shutdown(&self) {
        self.signal_shutdown();
        let rt = lock_unpoisoned(&self.runtime).take();
        if let Some(rt) = rt {
            if tokio::runtime::Handle::try_current().is_ok() {
                rt.shutdown_background();
            } else {
                rt.shutdown_timeout(Duration::from_secs(2));
            }
        }
    }
}

impl Drop for NetContext {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enter_online_rejects_pre_cancelled_and_offline_states() {
        let shutdown = CancelToken::new();
        let gate = NetworkGate::new(shutdown.clone());

        let pre_cancelled = CancelToken::new();
        pre_cancelled.cancel();
        assert!(matches!(
            gate.enter_online(&pre_cancelled),
            Err(OnlineGateError::Cancelled)
        ));

        let caller = CancelToken::new();
        assert!(gate.set_offline(true));
        assert!(matches!(
            gate.enter_online(&caller),
            Err(OnlineGateError::Offline)
        ));

        assert!(gate.set_offline(false));
        assert!(gate.enter_online(&caller).is_ok());

        shutdown.cancel();
        assert!(matches!(
            gate.enter_online(&caller),
            Err(OnlineGateError::Cancelled)
        ));
    }

    #[test]
    fn online_scope_distinguishes_rapid_offline_toggle_from_caller_cancel_and_shutdown() {
        let shutdown = CancelToken::new();
        let gate = NetworkGate::new(shutdown.clone());
        let caller = CancelToken::new();

        // Rapid Online -> Offline -> Online toggle while scope is held.
        let scope = match gate.enter_online(&caller) {
            Ok(scope) => scope,
            Err(err) => panic!("expected online scope, got {err:?}"),
        };
        assert!(gate.set_offline(true));
        assert!(gate.set_offline(false));
        assert!(scope.cancel_token().is_cancelled());
        assert!(scope.is_offline_abort());
        drop(scope);

        // Caller cancellation while offline must classify as caller cancel, not offline.
        let caller2 = CancelToken::new();
        let scope2 = match gate.enter_online(&caller2) {
            Ok(scope) => scope,
            Err(err) => panic!("expected online scope, got {err:?}"),
        };
        assert!(gate.set_offline(true));
        caller2.cancel();
        assert!(!scope2.is_offline_abort());
        drop(scope2);

        // Shutdown cancellation while offline must classify as shutdown cancel, not offline.
        assert!(gate.set_offline(false));
        let caller3 = CancelToken::new();
        let scope3 = match gate.enter_online(&caller3) {
            Ok(scope) => scope,
            Err(err) => panic!("expected online scope, got {err:?}"),
        };
        assert!(gate.set_offline(true));
        shutdown.cancel();
        assert!(!scope3.is_offline_abort());
    }
}
