//! Pure synchronous multi-source queue, in-flight tracking, dispatch planning,
//! and per-source failure/backoff state machine for [`crate::LiveTilePipeline`].

mod failures;
mod in_flight;
mod plan;
mod queue;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use veldmap_core::sync::CancelToken;
use veldmap_core::tile::{SourceId, TileKey, TilePriority};

use crate::basemap::LiveBasemapSpec;

use self::failures::{BackoffEntry, FailureMarker, FailureTracker};
pub(in crate::fetcher) use self::failures::{ScheduledBackoff, transient_backoff_delay};
use self::in_flight::InFlightTable;
pub(in crate::fetcher) use self::plan::TileTarget;
use self::queue::PendingQueues;

/// Observable status snapshot of the live tile pipeline (aggregate or
/// per-source) for the GIS HUD / UI.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NetworkStatus {
    pub in_flight: usize,
    pub queued: usize,
    pub completed_from_disk: u64,
    pub completed_from_net: u64,
    pub failed_count: u64,
    pub offline: bool,
    pub last_error: Option<String>,
}

/// Returns `true` when `key` is currently requested in `wanted` or is a pinned
/// coarsest `decode_rev == 0` root tile of an active spec with `pin_root()`.
pub(super) fn is_wanted_or_pinned_root(
    wanted: &HashMap<TileKey, TilePriority>,
    specs: &HashMap<SourceId, Arc<LiveBasemapSpec>>,
    key: &TileKey,
) -> bool {
    wanted.contains_key(key)
        || (key.decode_rev == 0
            && specs
                .get(&key.source)
                .is_some_and(|spec| spec.pin_root() && key.is_root_of(key.source)))
}

/// Precompute the set of non-root strict ancestors (`level >= 1`) of unready
/// entries in `last_wanted` that have no strictly finer ready carrier between
/// them and at least one wanted descendant.
///
/// Runs in one `O(W × D)` upward walk (stopping early on `level == 0`,
/// `is_ready`, or an already-visited ancestor), turning every in-flight
/// retention check into an `O(1)` lookup.
fn collect_useful_in_flight_ancestors(
    last_wanted: &HashMap<TileKey, TilePriority>,
    is_ready: &impl Fn(&TileKey) -> bool,
) -> HashSet<TileKey> {
    let mut useful = HashSet::new();
    for w in last_wanted.keys() {
        let mut cursor = w.parent();
        while let Some(cur) = cursor {
            if cur.level == 0 || is_ready(&cur) || !useful.insert(cur) {
                break;
            }
            cursor = cur.parent();
        }
    }
    useful
}

/// Parameters describing one transient HTTP/network failure for
/// [`PipelineState::mark_transient_backoff`].
pub(in crate::fetcher) struct TransientBackoffParams {
    pub(in crate::fetcher) now: Instant,
    pub(in crate::fetcher) base_backoff: Duration,
    pub(in crate::fetcher) max_backoff: Duration,
    pub(in crate::fetcher) retry_after: Option<Duration>,
    pub(in crate::fetcher) offline: bool,
    pub(in crate::fetcher) error_msg: Option<String>,
}

/// Explicit side-effect summary returned by in-flight state transitions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::fetcher) enum Transition {
    /// The tile's generation was already removed or no longer belonged to an
    /// active source; no state mutation or side effect applies.
    Stale,
    /// The tile's active generation was removed and the dispatcher loop should
    /// be notified.
    Applied {
        /// Whether observable HUD/UI status changed and the UI wakeup should fire.
        wakeup: bool,
    },
}

impl Transition {
    pub(in crate::fetcher) const APPLIED_SILENT: Self = Self::Applied { wakeup: false };
    pub(in crate::fetcher) const APPLIED_WAKEUP: Self = Self::Applied { wakeup: true };

    pub(in crate::fetcher) const fn is_applied(self) -> bool {
        matches!(self, Self::Applied { .. })
    }

    pub(in crate::fetcher) const fn should_wakeup(self) -> bool {
        matches!(self, Self::Applied { wakeup: true })
    }
}

#[derive(Default)]
struct StatusCounters {
    completed_from_disk: u64,
    completed_from_net: u64,
    failed_count: u64,
    offline: bool,
    last_error: Option<String>,
}

impl StatusCounters {
    fn reset_errors(&mut self) {
        self.failed_count = 0;
        self.offline = false;
        self.last_error = None;
    }

    fn record_failure(&mut self, offline: bool, error_msg: Option<String>) {
        self.failed_count = self.failed_count.saturating_add(1);
        if offline {
            self.offline = true;
        }
        if let Some(msg) = error_msg {
            self.last_error = Some(msg);
        }
    }
}

fn is_key_eligible(
    specs: &HashMap<SourceId, Arc<LiveBasemapSpec>>,
    in_flight: &InFlightTable,
    failures: &FailureTracker,
    key: &TileKey,
) -> bool {
    specs.contains_key(&key.source) && !in_flight.contains(key) && !failures.is_suppressed(key)
}

fn is_pending_eligible(
    specs: &HashMap<SourceId, Arc<LiveBasemapSpec>>,
    in_flight: &InFlightTable,
    failures: &FailureTracker,
    last_wanted: &HashMap<TileKey, TilePriority>,
    key: &TileKey,
    is_ready: &impl Fn(&TileKey) -> bool,
) -> bool {
    is_key_eligible(specs, in_flight, failures, key)
        && is_wanted_or_pinned_root(last_wanted, specs, key)
        && !is_ready(key)
}

#[derive(Default)]
pub(in crate::fetcher) struct PipelineState {
    has_disk_cache: bool,
    specs: HashMap<SourceId, Arc<LiveBasemapSpec>>,
    /// Unready, active-source, contract-valid keys and their priorities from
    /// the most recent `reconcile_wanted`, used by idle backoff retries and
    /// `retry_failed`.
    last_wanted: HashMap<TileKey, TilePriority>,
    pending: PendingQueues,
    in_flight: InFlightTable,
    disk_in_flight: usize,
    failures: FailureTracker,
    /// Per-source observable status counters so one failing Pass-2 overlay
    /// never marks the Pass-1 basemap offline.
    counters: HashMap<SourceId, StatusCounters>,
}

impl PipelineState {
    pub(in crate::fetcher) fn new(has_disk_cache: bool) -> Self {
        Self {
            has_disk_cache,
            ..Self::default()
        }
    }

    fn is_active_source(&self, source: SourceId) -> bool {
        self.specs.contains_key(&source)
    }

    fn is_queue_eligible(&self, key: &TileKey) -> bool {
        is_key_eligible(&self.specs, &self.in_flight, &self.failures, key)
    }

    fn finish_in_flight(&mut self, key: &TileKey, expected_gen: u64) -> bool {
        if !self.in_flight.remove_if_gen(key, expected_gen) {
            return false;
        }
        debug_assert!(self.is_active_source(key.source));
        self.is_active_source(key.source)
    }

    fn priority_for_key(&self, key: &TileKey) -> TilePriority {
        if let Some(&prio) = self.last_wanted.get(key) {
            return prio;
        }
        if key.decode_rev == 0
            && self
                .specs
                .get(&key.source)
                .is_some_and(|spec| spec.pin_root() && key.is_root_of(key.source))
        {
            return TilePriority::PINNED_ROOT;
        }
        TilePriority::LEAF_DEFAULT
    }

    fn requeue_eligible_entries(
        &mut self,
        entries: impl IntoIterator<Item = (TileKey, bool)>,
        is_ready: impl Fn(&TileKey) -> bool,
    ) {
        let has_disk_cache = self.has_disk_cache;
        for (key, retry_disk) in entries {
            if is_pending_eligible(
                &self.specs,
                &self.in_flight,
                &self.failures,
                &self.last_wanted,
                &key,
                &is_ready,
            ) && !self.pending.contains(&key)
            {
                let priority = self.priority_for_key(&key);
                self.pending
                    .insert_unique(key, priority, retry_disk && has_disk_cache);
            }
        }
    }

    /// Replace the active source set, cancelling in-flight tasks and clearing
    /// queues/failures/counters **strictly for removed or changed sources** so
    /// adding or removing a Pass-2 overlay never disrupts an active Pass-1
    /// basemap stream.
    pub(in crate::fetcher) fn set_active_specs(
        &mut self,
        next_specs: impl IntoIterator<Item = LiveBasemapSpec>,
    ) -> Option<(Vec<CancelToken>, Vec<String>)> {
        let mut merged: HashMap<SourceId, LiveBasemapSpec> = HashMap::new();
        for spec in next_specs {
            let id = spec.source_id();
            match merged.remove(&id) {
                Some(prev) => {
                    merged.insert(id, prev.merge_same_source(spec));
                }
                None => {
                    merged.insert(id, spec);
                }
            }
        }

        let mut removed_or_changed: HashSet<SourceId> = HashSet::new();
        let mut added_or_changed: HashSet<SourceId> = HashSet::new();
        for (&id, old) in &self.specs {
            match merged.get(&id) {
                Some(new) if old.as_ref() == new => {}
                Some(_) => {
                    removed_or_changed.insert(id);
                    added_or_changed.insert(id);
                }
                None => {
                    removed_or_changed.insert(id);
                }
            }
        }
        for &id in merged.keys() {
            if !self.specs.contains_key(&id) {
                added_or_changed.insert(id);
            }
        }

        if removed_or_changed.is_empty() && added_or_changed.is_empty() {
            return None;
        }

        let mut hosts: Vec<String> = Vec::new();
        let mut push_hosts = |src_hosts: &[String]| {
            for h in src_hosts {
                if !hosts.contains(h) {
                    hosts.push(h.clone());
                }
            }
        };
        for id in &removed_or_changed {
            if let Some(old) = self.specs.get(id) {
                push_hosts(old.hosts());
            }
        }
        for id in &added_or_changed {
            if let Some(new) = merged.get(id) {
                push_hosts(new.hosts());
            }
        }

        let cancelled = self
            .in_flight
            .retain_and_collect_cancelled(|k| !removed_or_changed.contains(&k.source));
        self.last_wanted
            .retain(|k, _| !removed_or_changed.contains(&k.source));
        self.pending
            .retain(|k| !removed_or_changed.contains(&k.source));
        self.failures
            .retain_sources(|src| !removed_or_changed.contains(src));
        for id in &removed_or_changed {
            self.counters.remove(id);
        }

        self.specs = merged
            .into_iter()
            .map(|(id, spec)| {
                self.counters.entry(id).or_default();
                (id, Arc::new(spec))
            })
            .collect();

        Some((cancelled, hosts))
    }

    pub(in crate::fetcher) fn reconcile_wanted<F>(
        &mut self,
        wanted: &HashMap<TileKey, TilePriority>,
        is_ready: &F,
        now: Instant,
    ) -> Option<Vec<CancelToken>>
    where
        F: Fn(&TileKey) -> bool,
    {
        if self.specs.is_empty() {
            self.last_wanted.clear();
            self.pending.clear();
            return None;
        }

        self.last_wanted.clear();
        for (&key, &priority) in wanted {
            if let Some(spec) = self.specs.get(&key.source)
                && !is_ready(&key)
                && key
                    .quad_id()
                    .is_some_and(|id| spec.validate_tile(id).is_ok())
            {
                self.last_wanted.insert(key, priority);
            }
        }

        let specs = &self.specs;
        let last_wanted = &self.last_wanted;
        let mut useful_ancestors: Option<HashSet<TileKey>> = None;
        let cancelled = self.in_flight.retain_and_collect_cancelled(|key| {
            if !specs.contains_key(&key.source) || is_ready(key) {
                return false;
            }
            if is_wanted_or_pinned_root(last_wanted, specs, key) {
                return true;
            }
            if key.level == 0 {
                return false;
            }
            let ancestors = useful_ancestors
                .get_or_insert_with(|| collect_useful_in_flight_ancestors(last_wanted, is_ready));
            ancestors.contains(key)
        });

        // Retain still-wanted / active-pinned-root entries in place: keep
        // `http` entries out of `disk` so disk misses never bounce back.
        let specs = &self.specs;
        let in_flight = &self.in_flight;
        let failures = &self.failures;
        let last_wanted = &self.last_wanted;
        self.pending.retain(|key| {
            is_pending_eligible(specs, in_flight, failures, last_wanted, key, is_ready)
        });

        // Drain expired backoffs (`until <= now`), routing `retry_disk: false`
        // (or all entries when no disk cache is configured) directly to `http`.
        let expired = self.failures.drain_expired_backoffs(now);
        self.requeue_eligible_entries(expired, is_ready);

        let has_disk_cache = self.has_disk_cache;
        for (&key, &priority) in &self.last_wanted {
            if self.is_queue_eligible(&key) {
                self.pending.insert_unique(key, priority, has_disk_cache);
            }
        }

        Some(cancelled)
    }

    pub(in crate::fetcher) fn retry_failed(&mut self) -> Vec<String> {
        let entries = self.failures.drain_for_retry(None);
        for c in self.counters.values_mut() {
            c.reset_errors();
        }
        let mut hosts = Vec::new();
        for spec in self.specs.values() {
            for h in spec.hosts() {
                if !hosts.contains(h) {
                    hosts.push(h.clone());
                }
            }
        }
        self.requeue_eligible_entries(entries, |_| false);
        hosts
    }

    pub(in crate::fetcher) fn retry_failed_source(&mut self, source: SourceId) -> Vec<String> {
        let entries = self.failures.drain_for_retry(Some(source));
        if let Some(c) = self.counters.get_mut(&source) {
            c.reset_errors();
        }
        let hosts = self
            .specs
            .get(&source)
            .map(|spec| spec.hosts().to_vec())
            .unwrap_or_default();
        self.requeue_eligible_entries(entries, |_| false);
        hosts
    }

    pub(in crate::fetcher) fn status_for_source(&self, source: SourceId) -> NetworkStatus {
        let counters = self.counters.get(&source);
        NetworkStatus {
            in_flight: self.in_flight.count_for_source(source),
            queued: self.pending.count_for_source(source),
            completed_from_disk: counters.map_or(0, |c| c.completed_from_disk),
            completed_from_net: counters.map_or(0, |c| c.completed_from_net),
            failed_count: counters.map_or(0, |c| c.failed_count),
            offline: counters.is_some_and(|c| c.offline),
            last_error: counters.and_then(|c| c.last_error.clone()),
        }
    }

    pub(in crate::fetcher) fn status(&self) -> NetworkStatus {
        let mut agg = NetworkStatus {
            in_flight: self.in_flight.len(),
            queued: self.pending.len(),
            ..NetworkStatus::default()
        };
        for c in self.counters.values() {
            agg.completed_from_disk = agg
                .completed_from_disk
                .saturating_add(c.completed_from_disk);
            agg.completed_from_net = agg.completed_from_net.saturating_add(c.completed_from_net);
            agg.failed_count = agg.failed_count.saturating_add(c.failed_count);
            agg.offline |= c.offline;
            if agg.last_error.is_none()
                && let Some(err) = &c.last_error
            {
                agg.last_error = Some(err.clone());
            }
        }
        agg
    }

    pub(in crate::fetcher) fn signal_shutdown(&mut self) -> Vec<CancelToken> {
        self.last_wanted.clear();
        self.pending.clear();
        self.in_flight.drain_tokens()
    }

    #[cfg(test)]
    pub(in crate::fetcher) fn register_in_flight_for_test(
        &mut self,
        key: TileKey,
        shutdown: &CancelToken,
    ) -> (u64, CancelToken) {
        self.in_flight.register(key, shutdown)
    }

    pub(in crate::fetcher) fn remove_in_flight_if_gen(
        &mut self,
        key: &TileKey,
        generation: u64,
    ) -> bool {
        self.in_flight.remove_if_gen(key, generation)
    }

    pub(in crate::fetcher) fn promote_disk_miss_to_http(
        &mut self,
        key: TileKey,
        generation: u64,
        can_requeue: bool,
    ) -> Transition {
        if !self.finish_in_flight(&key, generation) {
            return Transition::Stale;
        }
        if can_requeue
            && is_wanted_or_pinned_root(&self.last_wanted, &self.specs, &key)
            && !self.failures.is_suppressed(&key)
        {
            let priority = self.priority_for_key(&key);
            self.pending.insert_http(key, priority);
        }
        Transition::APPLIED_SILENT
    }

    pub(in crate::fetcher) fn requeue_offline_http(
        &mut self,
        key: TileKey,
        generation: u64,
    ) -> Transition {
        if !self.finish_in_flight(&key, generation) {
            return Transition::Stale;
        }
        if is_wanted_or_pinned_root(&self.last_wanted, &self.specs, &key)
            && !self.failures.is_suppressed(&key)
        {
            let priority = self.priority_for_key(&key);
            self.pending.insert_http(key, priority);
        }
        Transition::APPLIED_SILENT
    }

    pub(in crate::fetcher) fn release_disk_slot(&mut self) {
        self.disk_in_flight = self.disk_in_flight.saturating_sub(1);
    }

    pub(in crate::fetcher) fn mark_completed(
        &mut self,
        key: TileKey,
        generation: u64,
        from_disk: bool,
    ) -> Transition {
        if !self.finish_in_flight(&key, generation) {
            return Transition::Stale;
        }
        self.last_wanted.remove(&key);
        self.failures.clear_transient_attempts(&key);
        let counters = self.counters.entry(key.source).or_default();
        if from_disk {
            counters.completed_from_disk = counters.completed_from_disk.saturating_add(1);
        } else {
            counters.completed_from_net = counters.completed_from_net.saturating_add(1);
            counters.offline = false;
            counters.last_error = None;
        }
        Transition::APPLIED_SILENT
    }

    pub(in crate::fetcher) fn mark_empty_204(
        &mut self,
        key: TileKey,
        generation: u64,
    ) -> Transition {
        if !self.finish_in_flight(&key, generation) {
            return Transition::Stale;
        }
        self.last_wanted.remove(&key);
        self.failures
            .insert_failure(key, FailureMarker::Empty, &self.last_wanted);
        self.counters.entry(key.source).or_default().offline = false;
        Transition::APPLIED_WAKEUP
    }

    pub(in crate::fetcher) fn mark_terminal_failure(
        &mut self,
        key: TileKey,
        generation: u64,
        error_msg: Option<String>,
    ) -> Transition {
        if !self.finish_in_flight(&key, generation) {
            return Transition::Stale;
        }
        self.failures
            .insert_failure(key, FailureMarker::Terminal, &self.last_wanted);
        self.counters
            .entry(key.source)
            .or_default()
            .record_failure(false, error_msg);
        Transition::APPLIED_WAKEUP
    }

    pub(in crate::fetcher) fn mark_transient_backoff(
        &mut self,
        key: TileKey,
        generation: u64,
        params: TransientBackoffParams,
    ) -> (Transition, Option<ScheduledBackoff>) {
        if !self.finish_in_flight(&key, generation) {
            return (Transition::Stale, None);
        }
        let scheduled = self.failures.record_transient_backoff(
            key,
            params.now,
            params.base_backoff,
            params.max_backoff,
            params.retry_after,
            &self.last_wanted,
        );
        self.counters
            .entry(key.source)
            .or_default()
            .record_failure(params.offline, params.error_msg);
        (Transition::APPLIED_WAKEUP, scheduled)
    }

    pub(in crate::fetcher) fn extend_transient_backoff(
        &mut self,
        key: TileKey,
        now: Instant,
        attempt: u8,
        base_delay: Duration,
    ) -> Option<Duration> {
        self.failures
            .extend_backoff_delay(key, now, attempt, base_delay)
    }

    pub(in crate::fetcher) fn schedule_decode_backpressure(
        &mut self,
        key: TileKey,
        generation: u64,
        backoff: Duration,
        retry_disk: bool,
        now: Instant,
    ) -> Transition {
        if !self.finish_in_flight(&key, generation) {
            return Transition::Stale;
        }
        if self.is_queue_eligible(&key)
            && is_wanted_or_pinned_root(&self.last_wanted, &self.specs, &key)
        {
            self.failures.insert_backoff(
                key,
                BackoffEntry {
                    until: now + backoff,
                    retry_disk: retry_disk && self.has_disk_cache,
                },
                now,
                &self.last_wanted,
            );
        }
        Transition::APPLIED_SILENT
    }

    #[cfg(test)]
    fn insert_failure(&mut self, key: TileKey, marker: FailureMarker) {
        self.failures.insert_failure(key, marker, &self.last_wanted);
    }

    /// Prune all expired backoff entries (`until <= now`) and re-enqueue any
    /// that are still wanted or pinned active-source roots into `pending.disk`
    /// or `pending.http`.
    fn prune_expired_backoffs(&mut self, now: Instant) {
        if self.specs.is_empty() {
            self.failures.clear_backoffs();
            return;
        }
        let expired = self.failures.drain_expired_backoffs(now);
        self.requeue_eligible_entries(expired, |_| false);
    }
}

#[cfg(test)]
#[path = "state_tests.rs"]
mod tests;
