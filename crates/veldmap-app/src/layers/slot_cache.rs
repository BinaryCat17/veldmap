//! Composition-only bounded asynchronous slot cache (`AsyncSlotCache<K, V>`)
//! shared by `Timeline`, `DemMosaic`, and upcoming `DynamicSceneMosaic` layers.
//!
//! Encapsulates `Unloaded` (absent) / `Loading` / `Ready` / `Failed` state
//! transitions, `open_seq` + [`CancelToken`] fencing, retryable `defer_retry`
//! resets (for queue-full `Busy` and `Offline` aborts), multi-key pinning for
//! simultaneous Epoch A + B retention, deterministic non-pinned LRU eviction,
//! and `HashSet`-backed historical `seen_source_ids` / `seen_stream_keys`
//! tracking for leak-free VRAM/disk purges.

use std::collections::{HashMap, HashSet};
use std::hash::Hash;

use veldmap_core::sync::CancelToken;
use veldmap_core::tile::{SourceId, StreamKey};

/// Runtime lifecycle state of one occupied slot inside [`AsyncSlotCache`].
///
/// An absent key in the backing map represents the `Unloaded` state.
pub(in crate::layers) enum SlotState<V> {
    Loading { open_seq: u64, cancel: CancelToken },
    Ready { value: V, last_used_seq: u64 },
    Failed(String),
}

/// Bounded, composition-only asynchronous slot cache with multi-key pinning,
/// `open_seq` fencing, non-sticky `defer_retry`, non-pinned LRU eviction, and
/// `HashSet`-backed historical source/stream tracking.
pub(in crate::layers) struct AsyncSlotCache<K, V> {
    slots: HashMap<K, SlotState<V>>,
    max_ready: usize,
    max_in_flight: usize,
    use_seq: u64,
    seen_source_ids: HashSet<SourceId>,
    seen_stream_keys: HashSet<StreamKey>,
}

impl<K, V> AsyncSlotCache<K, V>
where
    K: Eq + Hash + Clone + Ord,
{
    pub(in crate::layers) fn new(max_ready: usize, max_in_flight: usize) -> Self {
        Self {
            slots: HashMap::new(),
            max_ready: max_ready.max(1),
            max_in_flight: max_in_flight.max(1),
            use_seq: 0,
            seen_source_ids: HashSet::new(),
            seen_stream_keys: HashSet::new(),
        }
    }

    fn next_use_seq(&mut self) -> u64 {
        let seq = self.use_seq;
        self.use_seq = self.use_seq.saturating_add(1);
        seq
    }

    pub(in crate::layers) fn ready_count(&self) -> usize {
        self.slots
            .values()
            .filter(|s| matches!(s, SlotState::Ready { .. }))
            .count()
    }

    pub(in crate::layers) fn in_flight_count(&self) -> usize {
        self.slots
            .values()
            .filter(|s| matches!(s, SlotState::Loading { .. }))
            .count()
    }

    pub(in crate::layers) fn failed_count(&self) -> usize {
        self.slots
            .values()
            .filter(|s| matches!(s, SlotState::Failed(_)))
            .count()
    }

    pub(in crate::layers) fn get(&self, key: &K) -> Option<&SlotState<V>> {
        self.slots.get(key)
    }

    pub(in crate::layers) fn get_ready(&self, key: &K) -> Option<&V> {
        match self.slots.get(key) {
            Some(SlotState::Ready { value, .. }) => Some(value),
            _ => None,
        }
    }

    pub(in crate::layers) fn get_ready_mut(&mut self, key: &K) -> Option<&mut V> {
        match self.slots.get_mut(key) {
            Some(SlotState::Ready { value, .. }) => Some(value),
            _ => None,
        }
    }

    pub(in crate::layers) fn is_unloaded(&self, key: &K) -> bool {
        !self.slots.contains_key(key)
    }

    pub(in crate::layers) fn is_ready(&self, key: &K) -> bool {
        matches!(self.slots.get(key), Some(SlotState::Ready { .. }))
    }

    #[cfg(test)]
    pub(in crate::layers) fn is_loading(&self, key: &K) -> bool {
        matches!(self.slots.get(key), Some(SlotState::Loading { .. }))
    }

    pub(in crate::layers) fn has_loading_seq(&self, key: &K, open_seq: u64) -> bool {
        matches!(
            self.slots.get(key),
            Some(SlotState::Loading { open_seq: seq, .. }) if *seq == open_seq
        )
    }

    pub(in crate::layers) fn ready_iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.slots.iter().filter_map(|(k, slot)| match slot {
            SlotState::Ready { value, .. } => Some((k, value)),
            _ => None,
        })
    }

    pub(in crate::layers) fn ready_iter_mut(&mut self) -> impl Iterator<Item = (&K, &mut V)> {
        self.slots.iter_mut().filter_map(|(k, slot)| match slot {
            SlotState::Ready { value, .. } => Some((k, value)),
            _ => None,
        })
    }

    pub(in crate::layers) fn ready_values(&self) -> impl Iterator<Item = &V> {
        self.ready_iter().map(|(_, v)| v)
    }

    pub(in crate::layers) fn ready_values_mut(&mut self) -> impl Iterator<Item = &mut V> {
        self.ready_iter_mut().map(|(_, v)| v)
    }

    pub(in crate::layers) fn first_failed_entry(&self) -> Option<(&K, &str)> {
        self.slots
            .iter()
            .filter_map(|(k, slot)| match slot {
                SlotState::Failed(msg) => Some((k, msg.as_str())),
                _ => None,
            })
            .min_by(|(a, _), (b, _)| a.cmp(b))
    }

    #[cfg(test)]
    pub(in crate::layers) fn first_failed_message(&self) -> Option<&str> {
        self.first_failed_entry().map(|(_, msg)| msg)
    }

    /// Update the LRU recency timestamp on a `Ready` slot. Returns `true` if
    /// `key` was `Ready`.
    pub(in crate::layers) fn touch(&mut self, key: &K) -> bool {
        let seq = self.next_use_seq();
        if let Some(SlotState::Ready { last_used_seq, .. }) = self.slots.get_mut(key) {
            *last_used_seq = seq;
            true
        } else {
            false
        }
    }

    /// Touch all `Ready` keys in `keys` so LRU retains them ahead of older
    /// unpinned slots.
    pub(in crate::layers) fn touch_all<'a>(&mut self, keys: impl IntoIterator<Item = &'a K>)
    where
        K: 'a,
    {
        for key in keys {
            self.touch(key);
        }
    }

    /// Transition an `Unloaded` slot into `Loading` if `in_flight_count < max_in_flight`,
    /// returning the child [`CancelToken`] bound to `parent_cancel`.
    pub(in crate::layers) fn begin_load(
        &mut self,
        key: K,
        open_seq: u64,
        parent_cancel: &CancelToken,
    ) -> Option<CancelToken> {
        if self.slots.contains_key(&key) || self.in_flight_count() >= self.max_in_flight {
            return None;
        }
        let cancel = parent_cancel.child_token();
        self.slots.insert(
            key,
            SlotState::Loading {
                open_seq,
                cancel: cancel.clone(),
            },
        );
        Some(cancel)
    }

    /// Commit a completed load if `(key, open_seq)` still matches the active
    /// `Loading` slot, then evict excess non-pinned `Ready` slots above
    /// `max_ready`.
    ///
    /// Returns `Ok(evicted)` on match or `Err(value)` when the completion was
    /// superseded/cancelled.
    pub(in crate::layers) fn complete_ok(
        &mut self,
        key: K,
        open_seq: u64,
        value: V,
        pinned: &HashSet<K>,
    ) -> Result<Vec<(K, V)>, V> {
        if !self.has_loading_seq(&key, open_seq) {
            return Err(value);
        }
        let last_used_seq = self.next_use_seq();
        self.slots.insert(
            key,
            SlotState::Ready {
                value,
                last_used_seq,
            },
        );
        Ok(self.evict_excess(pinned))
    }

    /// Transition a matching `Loading` slot into `Failed(error)`. Returns
    /// `false` if `(key, open_seq)` is stale or no longer loading.
    pub(in crate::layers) fn complete_err(
        &mut self,
        key: &K,
        open_seq: u64,
        error: String,
    ) -> bool {
        if !self.has_loading_seq(key, open_seq) {
            return false;
        }
        self.slots.insert(key.clone(), SlotState::Failed(error));
        true
    }

    /// Reset a matching `Loading` slot cleanly back to `Unloaded` (without
    /// recording a sticky `Failed` error) so transient `Busy` or `Offline`
    /// rejections retry automatically after backoff or reconnection.
    pub(in crate::layers) fn defer_retry(&mut self, key: &K, open_seq: u64) -> bool {
        if !self.has_loading_seq(key, open_seq) {
            return false;
        }
        if let Some(SlotState::Loading { cancel, .. }) = self.slots.remove(key) {
            cancel.cancel();
        }
        true
    }

    /// Cancel and remove every `Loading` slot whose key is not in `keep`.
    pub(in crate::layers) fn cancel_loading_except(&mut self, keep: &HashSet<K>) -> usize {
        let stale: Vec<K> = self
            .slots
            .iter()
            .filter(|&(k, slot)| matches!(slot, SlotState::Loading { .. }) && !keep.contains(k))
            .map(|(k, _)| k.clone())
            .collect();
        let count = stale.len();
        for key in stale {
            if let Some(SlotState::Loading { cancel, .. }) = self.slots.remove(&key) {
                cancel.cancel();
            }
        }
        count
    }

    /// Cancel and remove every `Loading` slot (e.g. on layer hide or shutdown).
    pub(in crate::layers) fn cancel_all_loading(&mut self) -> usize {
        let keys: Vec<K> = self
            .slots
            .iter()
            .filter(|&(_, slot)| matches!(slot, SlotState::Loading { .. }))
            .map(|(k, _)| k.clone())
            .collect();
        let count = keys.len();
        for key in keys {
            if let Some(SlotState::Loading { cancel, .. }) = self.slots.remove(&key) {
                cancel.cancel();
            }
        }
        count
    }

    /// Clear a single `Failed` slot back to `Unloaded` for manual retry.
    pub(in crate::layers) fn clear_failed_key(&mut self, key: &K) -> bool {
        if matches!(self.slots.get(key), Some(SlotState::Failed(_))) {
            self.slots.remove(key);
            true
        } else {
            false
        }
    }

    /// Clear all `Failed` slots back to `Unloaded`.
    pub(in crate::layers) fn clear_failed(&mut self) -> usize {
        let keys: Vec<K> = self
            .slots
            .iter()
            .filter(|&(_, slot)| matches!(slot, SlotState::Failed(_)))
            .map(|(k, _)| k.clone())
            .collect();
        let count = keys.len();
        for key in keys {
            self.slots.remove(&key);
        }
        count
    }

    /// Clear `Failed` slots whose key is not in `keep` (e.g. off-screen
    /// geocells that should retry automatically when panned back into view).
    pub(in crate::layers) fn clear_failed_except(&mut self, keep: &HashSet<K>) -> usize {
        let keys: Vec<K> = self
            .slots
            .iter()
            .filter(|&(k, slot)| matches!(slot, SlotState::Failed(_)) && !keep.contains(k))
            .map(|(k, _)| k.clone())
            .collect();
        let count = keys.len();
        for key in keys {
            self.slots.remove(&key);
        }
        count
    }

    /// Evict oldest non-pinned `Ready` slots until `ready_count() <= max_ready`,
    /// never evicting any key in `pinned` (preserving multi-key Epoch A + B
    /// retention). Ties break deterministically by `K::cmp`.
    pub(in crate::layers) fn evict_excess(&mut self, pinned: &HashSet<K>) -> Vec<(K, V)> {
        let mut evicted = Vec::new();
        while self.ready_count() > self.max_ready {
            let victim = self
                .slots
                .iter()
                .filter_map(|(k, slot)| match slot {
                    SlotState::Ready { last_used_seq, .. } if !pinned.contains(k) => {
                        Some((*last_used_seq, k.clone()))
                    }
                    _ => None,
                })
                .min_by(|(seq_a, ka), (seq_b, kb)| seq_a.cmp(seq_b).then_with(|| ka.cmp(kb)))
                .map(|(_, k)| k);
            let Some(victim_key) = victim else {
                break;
            };
            if let Some(SlotState::Ready { value, .. }) = self.slots.remove(&victim_key) {
                evicted.push((victim_key, value));
            }
        }
        evicted
    }

    /// Record a [`SourceId`] as historically opened by this cache so removal /
    /// workspace reset purges every touched source even after LRU eviction.
    pub(in crate::layers) fn record_seen_source(&mut self, source_id: SourceId) {
        self.seen_source_ids.insert(source_id);
    }

    /// Record a [`StreamKey`] as historically opened by this cache.
    pub(in crate::layers) fn record_seen_stream(&mut self, stream_key: StreamKey) {
        self.seen_stream_keys.insert(stream_key);
    }

    /// Return `true` if `source_id` has ever been opened in this slot cache
    /// (O(1) `HashSet` lookup, including LRU-evicted slots whose GPU tiles may
    /// still be warm).
    pub(in crate::layers) fn has_seen_source(&self, source_id: SourceId) -> bool {
        self.seen_source_ids.contains(&source_id)
    }

    /// Snapshot all historically opened [`SourceId`]s.
    pub(in crate::layers) fn seen_source_ids(&self) -> Vec<SourceId> {
        self.seen_source_ids.iter().copied().collect()
    }

    /// Snapshot all historically opened [`StreamKey`]s.
    pub(in crate::layers) fn seen_stream_keys(&self) -> Vec<StreamKey> {
        self.seen_stream_keys.iter().copied().collect()
    }

    #[cfg(test)]
    pub(in crate::layers) fn insert_failed_for_test(&mut self, key: K, error: String) {
        self.slots.insert(key, SlotState::Failed(error));
    }
}

#[cfg(test)]
#[path = "slot_cache_tests.rs"]
mod tests;
