//! Async singleflight and short-TTL coalescing cache for
//! [`StacClient::fetch_item_async`].

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::Notify;
use veldmap_core::sync::{CancelToken, lock_unpoisoned};

use super::client::StacClient;
use super::types::{StacAuth, StacError, StacItem};

/// Bounded maximum entries retained in [`StacItemFlightCache`] per epoch.
const MAX_ITEM_FLIGHT_CACHE_ENTRIES: usize = 64;

/// Default TTL for cached successful [`StacItem`] refreshes (`60 s`) so
/// concurrent bands of a restored recipe or timeline epoch coalesce without
/// replaying stale presigned asset URLs on long-lived sessions.
const DEFAULT_ITEM_FLIGHT_TTL: Duration = Duration::from_secs(60);

type ItemFlightKey = (u64, String, [u8; 32]);

#[derive(Clone)]
enum SlotState {
    Pending,
    Settled(Result<Arc<StacItem>, Arc<StacError>>),
    Aborted,
}

struct InFlightSlot {
    notify: Notify,
    state: Mutex<SlotState>,
}

impl InFlightSlot {
    fn new() -> Self {
        Self {
            notify: Notify::new(),
            state: Mutex::new(SlotState::Pending),
        }
    }

    fn finish(&self, next: SlotState) {
        {
            let mut st = lock_unpoisoned(&self.state);
            *st = next;
        }
        self.notify.notify_waiters();
    }
}

#[derive(Clone)]
enum ItemFlightState {
    InFlight(Arc<InFlightSlot>),
    Done {
        item: Arc<StacItem>,
        cached_at: Instant,
    },
}

/// Panic- and cancel-safe RAII cleanup guard for a leader in
/// [`StacItemFlightCache`]: removes the `InFlight` slot, marks the slot
/// `Aborted`, and wakes all waiting followers if the leader is cancelled or
/// panics before resolving.
struct ItemFlightLeaderGuard {
    state: Arc<Mutex<ItemFlightCacheInner>>,
    key: ItemFlightKey,
    slot: Arc<InFlightSlot>,
    settled: bool,
}

impl ItemFlightLeaderGuard {
    fn is_current_in_flight(&self, inner: &ItemFlightCacheInner) -> bool {
        matches!(
            inner.entries.get(&self.key),
            Some(ItemFlightState::InFlight(slot)) if Arc::ptr_eq(slot, &self.slot)
        )
    }

    fn remove_if_current(&self, inner: &mut ItemFlightCacheInner) {
        if self.is_current_in_flight(inner) {
            inner.entries.remove(&self.key);
        }
    }

    fn settle_ok(mut self, item: Arc<StacItem>, ttl: Duration) {
        self.settled = true;
        let now = Instant::now();
        {
            let mut inner = lock_unpoisoned(&self.state);
            if inner.entries.len() >= MAX_ITEM_FLIGHT_CACHE_ENTRIES {
                // First drop expired completed entries; if still full, evict
                // completed entries while preserving active `InFlight` slots.
                inner.entries.retain(|_, state| match state {
                    ItemFlightState::InFlight(_) => true,
                    ItemFlightState::Done { cached_at, .. } => {
                        now.saturating_duration_since(*cached_at) < ttl
                    }
                });
                if inner.entries.len() >= MAX_ITEM_FLIGHT_CACHE_ENTRIES {
                    inner
                        .entries
                        .retain(|_, state| matches!(state, ItemFlightState::InFlight(_)));
                }
            }
            if self.is_current_in_flight(&inner) {
                inner.entries.insert(
                    self.key.clone(),
                    ItemFlightState::Done {
                        item: Arc::clone(&item),
                        cached_at: now,
                    },
                );
            }
        }
        self.slot.finish(SlotState::Settled(Ok(item)));
    }

    fn settle_err(mut self, err: Arc<StacError>) {
        self.settled = true;
        {
            let mut inner = lock_unpoisoned(&self.state);
            // Never persist `Err` across calls so subsequent manual retries
            // issue a fresh request; currently parked followers still receive
            // `err` via `self.slot`.
            self.remove_if_current(&mut inner);
        }
        self.slot.finish(SlotState::Settled(Err(err)));
    }
}

impl Drop for ItemFlightLeaderGuard {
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

enum FlightSlotRole {
    Done(Arc<StacItem>),
    Follower(Arc<InFlightSlot>),
    Leader(Arc<InFlightSlot>),
}

#[derive(Default)]
struct ItemFlightCacheInner {
    last_epoch: u64,
    entries: HashMap<ItemFlightKey, ItemFlightState>,
}

async fn wait_follower(
    slot: &InFlightSlot,
    cancel: &CancelToken,
) -> Option<Result<Arc<StacItem>, Arc<StacError>>> {
    let notified = slot.notify.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();
    // Re-check slot state strictly after enabling notification so no leader
    // wakeup can be lost.
    {
        let st = lock_unpoisoned(&slot.state);
        match &*st {
            SlotState::Settled(res) => return Some(res.clone()),
            SlotState::Aborted => return None,
            SlotState::Pending => {}
        }
    }
    tokio::select! {
        biased;
        _ = cancel.cancelled() => return Some(Err(Arc::new(StacError::Cancelled))),
        _ = notified => {}
    }
    let st = lock_unpoisoned(&slot.state);
    match &*st {
        SlotState::Settled(res) => Some(res.clone()),
        SlotState::Aborted | SlotState::Pending => None,
    }
}

/// Async singleflight & short-TTL coalescing cache for [`StacClient::fetch_item_async`].
///
/// Deduplicates concurrent `401`/`403` `stac_item_href` refreshes across bands
/// of a restored `BandMath` recipe or timeline epoch keyed by
/// `(scope_epoch, item_href, auth_fingerprint)`, expires cached `Ok` items
/// after a short TTL (`60 s` by default), never persists errors across retries,
/// respects each follower's independent [`CancelToken`], and avoids lost
/// wakeups or leader-cancellation deadlocks.
#[derive(Clone)]
pub struct StacItemFlightCache {
    inner: Arc<Mutex<ItemFlightCacheInner>>,
    ttl: Duration,
}

impl Default for StacItemFlightCache {
    fn default() -> Self {
        Self::new()
    }
}

impl StacItemFlightCache {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(ItemFlightCacheInner::default())),
            ttl: DEFAULT_ITEM_FLIGHT_TTL,
        }
    }

    /// Construct a cache with a custom success-entry TTL.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_ttl(ttl: Duration) -> Self {
        Self {
            inner: Arc::new(Mutex::new(ItemFlightCacheInner::default())),
            ttl,
        }
    }

    fn acquire_slot(&self, scope_epoch: u64, key: &ItemFlightKey) -> FlightSlotRole {
        let now = Instant::now();
        let mut inner = lock_unpoisoned(&self.inner);
        if scope_epoch > inner.last_epoch {
            inner.last_epoch = scope_epoch;
            // Prune stale completed epochs while preserving active `InFlight`
            // slots so parked followers always wake cleanly.
            inner.entries.retain(|(ep, _, _), state| {
                *ep >= scope_epoch || matches!(state, ItemFlightState::InFlight(_))
            });
        }
        match inner.entries.get(key) {
            Some(ItemFlightState::Done { item, cached_at })
                if now.saturating_duration_since(*cached_at) < self.ttl =>
            {
                FlightSlotRole::Done(Arc::clone(item))
            }
            Some(ItemFlightState::InFlight(slot)) => FlightSlotRole::Follower(Arc::clone(slot)),
            None | Some(ItemFlightState::Done { .. }) => {
                let slot = Arc::new(InFlightSlot::new());
                inner
                    .entries
                    .insert(key.clone(), ItemFlightState::InFlight(Arc::clone(&slot)));
                FlightSlotRole::Leader(slot)
            }
        }
    }

    async fn run_leader(
        &self,
        guard: ItemFlightLeaderGuard,
        client: &StacClient,
        item_href: &str,
        auth: &StacAuth,
        cancel: &CancelToken,
    ) -> Result<Arc<StacItem>, Arc<StacError>> {
        match client.fetch_item_async(item_href, auth, cancel).await {
            Ok(item) => {
                let arc = Arc::new(item);
                guard.settle_ok(Arc::clone(&arc), self.ttl);
                Ok(arc)
            }
            Err(err) if err.is_cancelled() => {
                // Drop guard without settling so uncancelled followers can take
                // over leadership cleanly.
                drop(guard);
                Err(Arc::new(err))
            }
            Err(err) => {
                let arc_err = Arc::new(err);
                guard.settle_err(Arc::clone(&arc_err));
                Err(arc_err)
            }
        }
    }

    /// Fetch `item_href` coalesced across concurrent callers sharing the same
    /// `(scope_epoch, item_href, auth)` triple, serving recent `Ok` results
    /// within the cache TTL while never poisoning subsequent retries on error.
    pub async fn fetch_item_coalesced_async(
        &self,
        client: &StacClient,
        scope_epoch: u64,
        item_href: &str,
        auth: &StacAuth,
        cancel: &CancelToken,
    ) -> Result<Arc<StacItem>, Arc<StacError>> {
        let key: ItemFlightKey = (scope_epoch, item_href.to_owned(), auth.auth_fingerprint());
        loop {
            if cancel.is_cancelled() {
                return Err(Arc::new(StacError::Cancelled));
            }
            match self.acquire_slot(scope_epoch, &key) {
                FlightSlotRole::Done(item) => return Ok(item),
                FlightSlotRole::Follower(slot) => {
                    if let Some(outcome) = wait_follower(&slot, cancel).await {
                        return outcome;
                    }
                }
                FlightSlotRole::Leader(slot) => {
                    // We own the singleflight slot as leader with the exact slot
                    // published to any followers.
                    let guard = ItemFlightLeaderGuard {
                        state: Arc::clone(&self.inner),
                        key,
                        slot,
                        settled: false,
                    };
                    return self
                        .run_leader(guard, client, item_href, auth, cancel)
                        .await;
                }
            }
        }
    }
}
