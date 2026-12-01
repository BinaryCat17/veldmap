//! Generic async singleflight and variable-TTL coalescing cache.
//!
//! Deduplicates concurrent in-flight async fetches keyed by `K`, caches `Ok`
//! results with per-entry expiration (`expires_at: Instant`) and true LRU
//! eviction, never persists errors across retries, respects each caller's
//! independent [`CancelToken`], and avoids lost wakeups or leader-cancellation
//! deadlocks.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::hash::Hash;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::Notify;
use veldmap_core::sync::{CancelToken, lock_unpoisoned};

/// Default maximum completed entries retained by [`SingleflightTtlCache`].
pub const DEFAULT_SINGLEFLIGHT_MAX_ENTRIES: usize = 256;

/// Error returned by [`SingleflightTtlCache::get_or_fetch_with_ttl`].
///
/// Decouples singleflight cancellation/handoff from the underlying domain error
/// type `E`.
#[derive(Debug)]
pub enum FlightError<E> {
    /// The caller's [`CancelToken`] was cancelled before or during the fetch.
    Cancelled,
    /// The underlying leader fetch failed with a non-cancellation error.
    Inner(Arc<E>),
}

impl<E> Clone for FlightError<E> {
    fn clone(&self) -> Self {
        match self {
            Self::Cancelled => Self::Cancelled,
            Self::Inner(err) => Self::Inner(Arc::clone(err)),
        }
    }
}

impl<E> FlightError<E> {
    /// Wrap a domain error in [`Self::Inner`].
    pub fn inner(err: E) -> Self {
        Self::Inner(Arc::new(err))
    }

    /// Return whether this error represents caller cancellation.
    pub const fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }
}

impl<E: fmt::Display> fmt::Display for FlightError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("singleflight request cancelled"),
            Self::Inner(err) => fmt::Display::fmt(err, f),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for FlightError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Cancelled => None,
            Self::Inner(err) => Some(err.as_ref()),
        }
    }
}

enum SlotState<V, E> {
    Pending,
    Settled(Result<Arc<V>, Arc<E>>),
    Aborted,
}

struct InFlightSlot<V, E> {
    notify: Notify,
    state: Mutex<SlotState<V, E>>,
}

impl<V, E> InFlightSlot<V, E> {
    fn new() -> Self {
        Self {
            notify: Notify::new(),
            state: Mutex::new(SlotState::Pending),
        }
    }

    fn finish(&self, next: SlotState<V, E>) {
        {
            let mut st = lock_unpoisoned(&self.state);
            *st = next;
        }
        self.notify.notify_waiters();
    }
}

enum EntryState<V, E> {
    InFlight(Arc<InFlightSlot<V, E>>),
    Done {
        value: Arc<V>,
        expires_at: Instant,
        lru_seq: u64,
    },
}

struct CacheInner<K, V, E> {
    entries: HashMap<K, EntryState<V, E>>,
    next_lru_seq: u64,
}

impl<K, V, E> Default for CacheInner<K, V, E> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            next_lru_seq: 0,
        }
    }
}

impl<K: Eq + Hash + Clone, V, E> CacheInner<K, V, E> {
    fn next_seq(&mut self) -> u64 {
        self.next_lru_seq = self.next_lru_seq.wrapping_add(1);
        self.next_lru_seq
    }

    fn completed_count(&self) -> usize {
        self.entries
            .values()
            .filter(|state| matches!(state, EntryState::Done { .. }))
            .count()
    }

    fn evict_completed_if_full(&mut self, max_entries: usize, now: Instant) {
        if self.completed_count() < max_entries {
            return;
        }
        // First drop expired completed entries while preserving active flights.
        self.entries.retain(|_, state| match state {
            EntryState::InFlight(_) => true,
            EntryState::Done { expires_at, .. } => *expires_at > now,
        });
        // If still at capacity, evict the least-recently-used live completed
        // entries so hot short-TTL entries (e.g. active-window catalog pages)
        // are not evicted ahead of cold long-TTL entries.
        let mut done_count = self.completed_count();
        while done_count >= max_entries {
            let victim = self
                .entries
                .iter()
                .filter_map(|(k, state)| match state {
                    EntryState::Done { lru_seq, .. } => Some((*lru_seq, k)),
                    EntryState::InFlight(_) => None,
                })
                .min_by_key(|(seq, _)| *seq)
                .map(|(_, k)| k.clone());
            let Some(victim_key) = victim else {
                break;
            };
            self.entries.remove(&victim_key);
            done_count -= 1;
        }
    }
}

/// Panic- and cancel-safe RAII cleanup guard for a leader in
/// [`SingleflightTtlCache`]: removes the `InFlight` slot, marks the slot
/// `Aborted`, and wakes waiting followers if the leader is cancelled or panics
/// before settling.
struct LeaderGuard<K: Eq + Hash + Clone, V, E> {
    state: Arc<Mutex<CacheInner<K, V, E>>>,
    max_entries: usize,
    key: K,
    slot: Arc<InFlightSlot<V, E>>,
    settled: bool,
}

impl<K: Eq + Hash + Clone, V, E> LeaderGuard<K, V, E> {
    fn is_current_in_flight(&self, inner: &CacheInner<K, V, E>) -> bool {
        matches!(
            inner.entries.get(&self.key),
            Some(EntryState::InFlight(slot)) if Arc::ptr_eq(slot, &self.slot)
        )
    }

    fn remove_if_current(&self, inner: &mut CacheInner<K, V, E>) {
        if self.is_current_in_flight(inner) {
            inner.entries.remove(&self.key);
        }
    }

    fn settle_ok(mut self, value: Arc<V>, ttl: Duration) {
        self.settled = true;
        let now = Instant::now();
        {
            let mut inner = lock_unpoisoned(&self.state);
            if ttl.is_zero() {
                self.remove_if_current(&mut inner);
            } else if self.is_current_in_flight(&inner) {
                if let Some(expires_at) = now.checked_add(ttl) {
                    inner.entries.remove(&self.key);
                    inner.evict_completed_if_full(self.max_entries, now);
                    let lru_seq = inner.next_seq();
                    inner.entries.insert(
                        self.key.clone(),
                        EntryState::Done {
                            value: Arc::clone(&value),
                            expires_at,
                            lru_seq,
                        },
                    );
                } else {
                    self.remove_if_current(&mut inner);
                }
            }
        }
        self.slot.finish(SlotState::Settled(Ok(value)));
    }

    fn settle_err(mut self, err: Arc<E>) {
        self.settled = true;
        {
            let mut inner = lock_unpoisoned(&self.state);
            // Never persist `Err` across calls so subsequent retries issue a
            // fresh request; currently parked followers still receive `err`.
            self.remove_if_current(&mut inner);
        }
        self.slot.finish(SlotState::Settled(Err(err)));
    }
}

impl<K: Eq + Hash + Clone, V, E> Drop for LeaderGuard<K, V, E> {
    fn drop(&mut self) {
        if !self.settled {
            {
                let mut inner = lock_unpoisoned(&self.state);
                self.remove_if_current(&mut inner);
            }
            self.slot.finish(SlotState::Aborted);
        }
    }
}

enum SlotRole<V, E> {
    Done(Arc<V>),
    Follower(Arc<InFlightSlot<V, E>>),
    Leader(Arc<InFlightSlot<V, E>>),
}

async fn wait_follower<V, E>(
    slot: &InFlightSlot<V, E>,
    cancel: &CancelToken,
) -> Option<Result<Arc<V>, FlightError<E>>> {
    let notified = slot.notify.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();
    // Re-check slot state strictly after enabling notification so no leader
    // wakeup can be lost.
    {
        let st = lock_unpoisoned(&slot.state);
        match &*st {
            SlotState::Settled(Ok(val)) => return Some(Ok(Arc::clone(val))),
            SlotState::Settled(Err(err)) => return Some(Err(FlightError::Inner(Arc::clone(err)))),
            SlotState::Aborted => return None,
            SlotState::Pending => {}
        }
    }
    tokio::select! {
        biased;
        _ = cancel.cancelled() => return Some(Err(FlightError::Cancelled)),
        _ = notified => {}
    }
    let st = lock_unpoisoned(&slot.state);
    match &*st {
        SlotState::Settled(Ok(val)) => Some(Ok(Arc::clone(val))),
        SlotState::Settled(Err(err)) => Some(Err(FlightError::Inner(Arc::clone(err)))),
        SlotState::Aborted | SlotState::Pending => None,
    }
}

/// Generic async singleflight and per-entry TTL coalescing cache.
///
/// Coalesces concurrent fetches for the same key `K`, caches `Ok` values until
/// their per-entry expiration (`now + ttl`), never persists errors, hands off
/// leadership cleanly if a leader is cancelled or panics, and bounds completed
/// entries via expired-first + true LRU eviction.
pub struct SingleflightTtlCache<K, V, E> {
    inner: Arc<Mutex<CacheInner<K, V, E>>>,
    max_entries: usize,
}

impl<K, V, E> Clone for SingleflightTtlCache<K, V, E> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            max_entries: self.max_entries,
        }
    }
}

impl<K, V, E> Default for SingleflightTtlCache<K, V, E> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K, V, E> SingleflightTtlCache<K, V, E> {
    /// Construct a cache with [`DEFAULT_SINGLEFLIGHT_MAX_ENTRIES`].
    pub fn new() -> Self {
        Self::with_config(DEFAULT_SINGLEFLIGHT_MAX_ENTRIES)
    }

    /// Construct a cache bounded to at least `1` completed entry.
    pub fn with_config(max_entries: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(CacheInner::default())),
            max_entries: max_entries.max(1),
        }
    }

    /// Remove completed entries for which `keep(key)` returns `false`, while
    /// preserving all active `InFlight` slots so parked followers always wake.
    pub fn prune_completed(&self, mut keep: impl FnMut(&K) -> bool) {
        let mut inner = lock_unpoisoned(&self.inner);
        inner.entries.retain(|key, state| match state {
            EntryState::InFlight(_) => true,
            EntryState::Done { .. } => keep(key),
        });
    }

    /// Drop all completed entries while preserving active `InFlight` slots.
    pub fn clear_completed(&self) {
        self.prune_completed(|_| false);
    }

    /// Return a non-expired completed entry for `key`, bumping its LRU
    /// recency, without starting or joining an in-flight network request.
    pub fn get_cached(&self, key: &K) -> Option<Arc<V>>
    where
        K: Eq + Hash + Clone,
    {
        let now = Instant::now();
        let mut inner = lock_unpoisoned(&self.inner);
        let is_live = matches!(
            inner.entries.get(key),
            Some(EntryState::Done { expires_at, .. }) if *expires_at > now
        );
        if !is_live {
            return None;
        }
        let next_seq = inner.next_seq();
        if let Some(EntryState::Done { value, lru_seq, .. }) = inner.entries.get_mut(key) {
            *lru_seq = next_seq;
            return Some(Arc::clone(value));
        }
        None
    }

    /// Insert a completed entry into the cache with `ttl` unless an in-flight
    /// leader is already active for `key`.
    pub fn insert_cached(&self, key: K, value: Arc<V>, ttl: Duration)
    where
        K: Eq + Hash + Clone,
    {
        if ttl.is_zero() {
            return;
        }
        let now = Instant::now();
        let Some(expires_at) = now.checked_add(ttl) else {
            return;
        };
        let mut inner = lock_unpoisoned(&self.inner);
        if matches!(inner.entries.get(&key), Some(EntryState::InFlight(_))) {
            return;
        }
        inner.entries.remove(&key);
        inner.evict_completed_if_full(self.max_entries, now);
        let lru_seq = inner.next_seq();
        inner.entries.insert(
            key,
            EntryState::Done {
                value,
                expires_at,
                lru_seq,
            },
        );
    }

    /// Return the current number of entries (completed + in-flight).
    pub fn len(&self) -> usize {
        lock_unpoisoned(&self.inner).entries.len()
    }

    /// Return whether the cache holds zero entries.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl<K, V, E> SingleflightTtlCache<K, V, E>
where
    K: Eq + Hash + Clone,
{
    fn acquire_slot(&self, key: &K) -> SlotRole<V, E> {
        let now = Instant::now();
        let mut inner = lock_unpoisoned(&self.inner);
        let hit = match inner.entries.get(key) {
            Some(EntryState::Done {
                value, expires_at, ..
            }) if *expires_at > now => Some(Arc::clone(value)),
            _ => None,
        };
        if let Some(value) = hit {
            let lru_seq = inner.next_seq();
            if let Some(EntryState::Done { lru_seq: slot, .. }) = inner.entries.get_mut(key) {
                *slot = lru_seq;
            }
            return SlotRole::Done(value);
        }
        if let Some(EntryState::InFlight(slot)) = inner.entries.get(key) {
            return SlotRole::Follower(Arc::clone(slot));
        }
        let slot = Arc::new(InFlightSlot::new());
        inner
            .entries
            .insert(key.clone(), EntryState::InFlight(Arc::clone(&slot)));
        SlotRole::Leader(slot)
    }

    /// Return a fresh cached value for `key`, coalesce onto an in-flight
    /// leader, or execute `fetch` as the leader and cache the resulting
    /// `(value, ttl)` on success.
    ///
    /// Cancelling `cancel` (or returning [`FlightError::Cancelled`] from
    /// `fetch`) aborts leadership immediately without settling an error so
    /// uncancelled followers can take over.
    pub async fn get_or_fetch_with_ttl<F, Fut>(
        &self,
        key: K,
        cancel: &CancelToken,
        fetch: F,
    ) -> Result<Arc<V>, FlightError<E>>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<(V, Duration), FlightError<E>>>,
    {
        let mut fetch_opt = Some(fetch);
        loop {
            if cancel.is_cancelled() {
                return Err(FlightError::Cancelled);
            }
            match self.acquire_slot(&key) {
                SlotRole::Done(value) => return Ok(value),
                SlotRole::Follower(slot) => {
                    if let Some(outcome) = wait_follower(&slot, cancel).await {
                        return outcome;
                    }
                }
                SlotRole::Leader(slot) => {
                    let guard = LeaderGuard {
                        state: Arc::clone(&self.inner),
                        max_entries: self.max_entries,
                        key,
                        slot,
                        settled: false,
                    };
                    let Some(run) = fetch_opt.take() else {
                        return Err(FlightError::Cancelled);
                    };
                    let outcome = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => Err(FlightError::Cancelled),
                        res = run() => res,
                    };
                    return match outcome {
                        Ok((value, ttl)) => {
                            let arc = Arc::new(value);
                            guard.settle_ok(Arc::clone(&arc), ttl);
                            Ok(arc)
                        }
                        Err(FlightError::Cancelled) => {
                            // Drop guard without settling so uncancelled
                            // followers can elect a new leader cleanly.
                            drop(guard);
                            Err(FlightError::Cancelled)
                        }
                        Err(FlightError::Inner(err)) => {
                            guard.settle_err(Arc::clone(&err));
                            Err(FlightError::Inner(err))
                        }
                    };
                }
            }
        }
    }

    /// Convenience wrapper over [`Self::get_or_fetch_with_ttl`] using a fixed
    /// `ttl` for successful results.
    pub async fn get_or_fetch<F, Fut>(
        &self,
        key: K,
        ttl: Duration,
        cancel: &CancelToken,
        fetch: F,
    ) -> Result<Arc<V>, FlightError<E>>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<V, FlightError<E>>>,
    {
        self.get_or_fetch_with_ttl(key, cancel, || async move {
            let value = fetch().await?;
            Ok((value, ttl))
        })
        .await
    }
}

#[cfg(test)]
#[path = "singleflight_tests.rs"]
mod tests;
