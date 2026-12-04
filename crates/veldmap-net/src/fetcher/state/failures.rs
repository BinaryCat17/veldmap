//! Bounded failure-marker and exponential retry-backoff tracking for
//! [`super::PipelineState`].

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::time::{Duration, Instant};

use veldmap_core::tile::{SourceId, TileKey, TilePriority};

/// Upper bound on retained permanent/empty per-tile markers, active backoffs,
/// and transient retry counters to prevent unbounded memory growth on sparse
/// 404/204 or flaky layers over long sessions.
pub(super) const MAX_FAILURE_ENTRIES: usize = 4096;

/// Compute deterministic exponential transient retry backoff for consecutive
/// failure index `attempt` (`0` -> `base`, `1` -> `2.5x`, `2` -> `6x`, `3+` ->
/// capped at `max_backoff.max(base)`).
///
/// With defaults (`base = 2s`, `max_backoff = 15s`), yields exact progression:
/// `2s -> 5s -> 12s -> 15s (capped)`.
pub(in crate::fetcher) fn transient_backoff_delay(
    base: Duration,
    max_backoff: Duration,
    attempt: u8,
) -> Duration {
    let cap = max_backoff.max(base);
    let scaled = match attempt {
        0 => base,
        1 => (base.saturating_mul(5) / 2).max(base),
        2 => base.saturating_mul(6),
        _ => cap,
    };
    scaled.min(cap)
}

/// Add bounded deterministic jitter (`+0..=25%` of `delay`) derived from
/// hashing `(key, attempt)` so synchronized batch failures spread retries over
/// time instead of thundering back in lockstep.
pub(super) fn jittered_backoff_delay(key: TileKey, attempt: u8, delay: Duration) -> Duration {
    let mut hasher = DefaultHasher::new();
    (key, attempt).hash(&mut hasher);
    // Map hash into [0, 250] permille (0.0% ..= 25.0% additional jitter).
    let extra_permille = (hasher.finish() % 251) as u32;
    let extra = delay.saturating_mul(extra_permille) / 1000;
    delay.saturating_add(extra)
}

/// Scheduled transient retry outcome returned by
/// [`FailureTracker::record_transient_backoff`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::fetcher) struct ScheduledBackoff {
    pub(in crate::fetcher) attempt: u8,
    pub(in crate::fetcher) delay: Duration,
    pub(in crate::fetcher) until: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FailureMarker {
    Terminal,
    /// HTTP `204 No Content`: suppresses infinite refetch without flagging an error.
    Empty,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct BackoffEntry {
    pub(super) until: Instant,
    pub(super) retry_disk: bool,
}

#[derive(Default)]
pub(super) struct FailureTracker {
    /// Permanent (`Terminal`) or valid-empty (`204 No Content`) tile markers.
    failures: HashMap<TileKey, FailureMarker>,
    /// Active retry cooldowns (kept separate from `failures` so cap pruning
    /// never drops retries and `retry_failed` preserves valid `204` markers).
    backoffs: HashMap<TileKey, BackoffEntry>,
    /// Consecutive transient failure counts per tile driving exponential retry
    /// backoff, reset on completion, terminal/empty classification, manual
    /// retry, or source removal.
    transient_attempts: HashMap<TileKey, u8>,
}

impl FailureTracker {
    pub(super) fn retain_sources(&mut self, mut keep: impl FnMut(&SourceId) -> bool) {
        self.failures.retain(|k, _| keep(&k.source));
        self.backoffs.retain(|k, _| keep(&k.source));
        self.transient_attempts.retain(|k, _| keep(&k.source));
    }

    pub(super) fn clear_backoffs(&mut self) {
        self.backoffs.clear();
        self.transient_attempts.clear();
    }

    pub(super) fn clear_transient_attempts(&mut self, key: &TileKey) {
        self.transient_attempts.remove(key);
    }

    pub(super) fn is_suppressed(&self, key: &TileKey) -> bool {
        self.failures.contains_key(key) || self.backoffs.contains_key(key)
    }

    #[cfg(test)]
    pub(super) fn has_failure(&self, key: &TileKey) -> bool {
        self.failures.contains_key(key)
    }

    pub(super) fn insert_failure(
        &mut self,
        key: TileKey,
        marker: FailureMarker,
        last_wanted: &HashMap<TileKey, TilePriority>,
    ) {
        self.backoffs.remove(&key);
        self.transient_attempts.remove(&key);
        if self.failures.len() >= MAX_FAILURE_ENTRIES && !self.failures.contains_key(&key) {
            self.failures.retain(|k, _| last_wanted.contains_key(k));
            if self.failures.len() >= MAX_FAILURE_ENTRIES {
                let evict_key = self
                    .failures
                    .iter()
                    .find(|(_, m)| **m == FailureMarker::Terminal)
                    .map(|(k, _)| *k)
                    .or_else(|| self.failures.keys().next().copied());
                if let Some(evict_key) = evict_key {
                    self.failures.remove(&evict_key);
                }
            }
        }
        self.failures.insert(key, marker);
    }

    fn prune_backoffs_to_cap(
        &mut self,
        incoming: &TileKey,
        now: Instant,
        last_wanted: &HashMap<TileKey, TilePriority>,
    ) {
        if self.backoffs.len() < MAX_FAILURE_ENTRIES || self.backoffs.contains_key(incoming) {
            return;
        }
        // 1. Prune expired cooldowns (`until <= now`) first.
        self.backoffs.retain(|_, entry| entry.until > now);
        if self.backoffs.len() < MAX_FAILURE_ENTRIES {
            return;
        }
        // 2. Drop non-wanted entries if still at cap.
        self.backoffs.retain(|k, _| last_wanted.contains_key(k));
        // 3. If every entry is both unexpired and wanted, evict the soonest-to-expire.
        if self.backoffs.len() >= MAX_FAILURE_ENTRIES
            && let Some(evict_key) = self
                .backoffs
                .iter()
                .min_by_key(|(_, entry)| entry.until)
                .map(|(&k, _)| k)
        {
            self.backoffs.remove(&evict_key);
        }
    }

    pub(super) fn insert_backoff(
        &mut self,
        key: TileKey,
        entry: BackoffEntry,
        now: Instant,
        last_wanted: &HashMap<TileKey, TilePriority>,
    ) {
        if !self.failures.contains_key(&key) {
            self.prune_backoffs_to_cap(&key, now, last_wanted);
            self.backoffs.insert(key, entry);
        }
    }

    /// Record a transient HTTP/network failure for `key`, scaling delay
    /// exponentially across consecutive failures (unless `retry_after`
    /// specifies an explicit server `Retry-After` duration) and applying
    /// bounded deterministic `+0..=25%` jitter to prevent synchronized retry
    /// storms.
    pub(super) fn record_transient_backoff(
        &mut self,
        key: TileKey,
        now: Instant,
        base_backoff: Duration,
        max_backoff: Duration,
        retry_after: Option<Duration>,
        last_wanted: &HashMap<TileKey, TilePriority>,
    ) -> Option<ScheduledBackoff> {
        if self.failures.contains_key(&key) {
            return None;
        }
        if self.transient_attempts.len() >= MAX_FAILURE_ENTRIES
            && !self.transient_attempts.contains_key(&key)
        {
            let backoffs = &self.backoffs;
            self.transient_attempts
                .retain(|k, _| backoffs.contains_key(k) || last_wanted.contains_key(k));
            if self.transient_attempts.len() >= MAX_FAILURE_ENTRIES
                && let Some(evict_key) = self.transient_attempts.keys().next().copied()
            {
                self.transient_attempts.remove(&evict_key);
            }
        }
        let attempt = self.transient_attempts.get(&key).copied().unwrap_or(0);
        let base_delay = retry_after
            .unwrap_or_else(|| transient_backoff_delay(base_backoff, max_backoff, attempt));
        let delay = jittered_backoff_delay(key, attempt, base_delay);
        self.transient_attempts
            .insert(key, attempt.saturating_add(1));
        let until = now + delay;
        self.prune_backoffs_to_cap(&key, now, last_wanted);
        self.backoffs.insert(
            key,
            BackoffEntry {
                until,
                retry_disk: false,
            },
        );
        Some(ScheduledBackoff {
            attempt,
            delay,
            until,
        })
    }

    /// Extend an active per-tile backoff deadline to at least
    /// `now + jittered_backoff_delay(key, attempt, base_delay)` (used when
    /// host-level `429`/`503` escalation exceeds the tile's own attempt).
    pub(super) fn extend_backoff_delay(
        &mut self,
        key: TileKey,
        now: Instant,
        attempt: u8,
        base_delay: Duration,
    ) -> Option<Duration> {
        let entry = self.backoffs.get_mut(&key)?;
        let delay = jittered_backoff_delay(key, attempt, base_delay);
        let candidate_until = now + delay;
        if candidate_until > entry.until {
            entry.until = candidate_until;
            Some(delay)
        } else {
            Some(entry.until.saturating_duration_since(now))
        }
    }

    pub(super) fn drain_expired_backoffs(&mut self, now: Instant) -> Vec<(TileKey, bool)> {
        let mut expired = Vec::new();
        self.backoffs.retain(|&key, entry| {
            if entry.until <= now {
                expired.push((key, entry.retry_disk));
                false
            } else {
                true
            }
        });
        expired
    }

    /// Clear all `Terminal` failures, active backoffs, and transient retry
    /// counters for manual retry (optionally filtered to `only_source`),
    /// preserving valid `204 Empty` markers and returning `(key, retry_disk)`
    /// candidates to re-queue.
    pub(super) fn drain_for_retry(
        &mut self,
        only_source: Option<SourceId>,
    ) -> Vec<(TileKey, bool)> {
        let matches = |k: &TileKey| only_source.is_none_or(|src| k.source == src);
        let mut entries: Vec<(TileKey, bool)> = Vec::new();
        self.failures.retain(|&key, marker| {
            if !matches(&key) {
                return true;
            }
            match marker {
                FailureMarker::Empty => true,
                FailureMarker::Terminal => {
                    entries.push((key, true));
                    false
                }
            }
        });
        self.backoffs.retain(|&key, entry| {
            if matches(&key) {
                entries.push((key, entry.retry_disk));
                false
            } else {
                true
            }
        });
        self.transient_attempts.retain(|k, _| !matches(k));
        entries
    }

    pub(super) fn earliest_wanted_backoff(
        &self,
        now: Instant,
        is_wanted: impl Fn(&TileKey) -> bool,
    ) -> Option<Instant> {
        self.backoffs
            .iter()
            .filter_map(|(k, entry)| (entry.until > now && is_wanted(k)).then_some(entry.until))
            .min()
    }

    #[cfg(test)]
    pub(super) fn failure_marker(&self, key: &TileKey) -> Option<FailureMarker> {
        self.failures.get(key).copied()
    }

    #[cfg(test)]
    pub(super) fn failure_len(&self) -> usize {
        self.failures.len()
    }

    #[cfg(test)]
    pub(super) fn has_backoff(&self, key: &TileKey) -> bool {
        self.backoffs.contains_key(key)
    }

    #[cfg(test)]
    pub(super) fn backoff_len(&self) -> usize {
        self.backoffs.len()
    }
}
