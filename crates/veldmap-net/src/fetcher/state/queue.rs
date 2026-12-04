//! Prioritized deduplicated `TileKey` queue backed by a `HashMap` + `BTreeSet`
//! for O(1) membership lookup, O(log N) insertion / in-place reprioritization /
//! removal, and highest-priority pop (pinned root -> center-first coarse
//! progressive ancestors -> center-first leaves, breaking ties coarsest-first).

use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap};

use veldmap_core::tile::{SourceId, TileKey, TilePriority};

/// Total-ordering wrapper pairing a [`TilePriority`] with a [`TileKey`],
/// strictly consistent with `Eq` via [`TilePriority::order_key`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct OrderedTileEntry {
    priority: TilePriority,
    key: TileKey,
}

impl Ord for OrderedTileEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        self.priority
            .order_key(self.key)
            .cmp(&other.priority.order_key(other.key))
    }
}

impl PartialOrd for OrderedTileEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Default)]
struct PrioritizedTileQueue {
    by_key: HashMap<TileKey, TilePriority>,
    ordered: BTreeSet<OrderedTileEntry>,
}

impl PrioritizedTileQueue {
    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.by_key.is_empty()
    }

    fn len(&self) -> usize {
        self.by_key.len()
    }

    fn count_for_source(&self, source: SourceId) -> usize {
        self.by_key.keys().filter(|k| k.source == source).count()
    }

    fn clear(&mut self) {
        self.by_key.clear();
        self.ordered.clear();
    }

    fn pop(&mut self) -> Option<(TileKey, TilePriority)> {
        let entry = self.ordered.pop_first()?;
        self.by_key.remove(&entry.key);
        Some((entry.key, entry.priority))
    }

    fn contains(&self, key: &TileKey) -> bool {
        self.by_key.contains_key(key)
    }

    /// Insert `key` with `priority` (returning `true`), or update its priority
    /// in place if already queued (returning `false`).
    fn insert_or_update(&mut self, key: TileKey, priority: TilePriority) -> bool {
        if let Some(&old_priority) = self.by_key.get(&key) {
            if old_priority != priority {
                self.ordered.remove(&OrderedTileEntry {
                    priority: old_priority,
                    key,
                });
                self.by_key.insert(key, priority);
                self.ordered.insert(OrderedTileEntry { priority, key });
            }
            return false;
        }
        self.by_key.insert(key, priority);
        self.ordered.insert(OrderedTileEntry { priority, key });
        true
    }

    /// Update the queued priority of `key` iff it is already present.
    fn update_priority_if_present(&mut self, key: &TileKey, priority: TilePriority) {
        if let Some(&old_priority) = self.by_key.get(key)
            && old_priority != priority
        {
            self.ordered.remove(&OrderedTileEntry {
                priority: old_priority,
                key: *key,
            });
            self.by_key.insert(*key, priority);
            self.ordered.insert(OrderedTileEntry {
                priority,
                key: *key,
            });
        }
    }

    fn remove(&mut self, key: &TileKey) -> bool {
        let Some(priority) = self.by_key.remove(key) else {
            return false;
        };
        self.ordered.remove(&OrderedTileEntry {
            priority,
            key: *key,
        });
        true
    }

    /// Retain only entries matching `keep` in place across both indices.
    fn retain(&mut self, mut keep: impl FnMut(&TileKey) -> bool) {
        let by_key = &mut self.by_key;
        self.ordered.retain(|entry| {
            let ok = keep(&entry.key);
            if !ok {
                by_key.remove(&entry.key);
            }
            ok
        });
    }
}

/// Disjoint two-stage prioritized pending queues structurally maintaining
/// `disk ∩ http = ∅` so disk misses never bounce back to disk lookup while
/// still reprioritizing in place as the camera moves.
#[derive(Default)]
pub(super) struct PendingQueues {
    /// Prioritized queue awaiting fast local disk-cache lookup.
    disk: PrioritizedTileQueue,
    /// Prioritized queue of disk misses awaiting an HTTP per-host slot.
    http: PrioritizedTileQueue,
}

impl PendingQueues {
    pub(super) fn clear(&mut self) {
        self.disk.clear();
        self.http.clear();
    }

    pub(super) fn len(&self) -> usize {
        self.disk.len().saturating_add(self.http.len())
    }

    pub(super) fn count_for_source(&self, source: SourceId) -> usize {
        self.disk
            .count_for_source(source)
            .saturating_add(self.http.count_for_source(source))
    }

    pub(super) fn contains(&self, key: &TileKey) -> bool {
        self.disk.contains(key) || self.http.contains(key)
    }

    /// Enqueue `key` for disk lookup unless it is already awaiting HTTP
    /// (preserving `disk ∩ http = ∅` so disk misses never bounce back, while
    /// updating its HTTP priority in place).
    pub(super) fn insert_disk(&mut self, key: TileKey, priority: TilePriority) -> bool {
        if self.http.contains(&key) {
            self.http.update_priority_if_present(&key, priority);
            return false;
        }
        self.disk.insert_or_update(key, priority)
    }

    /// Enqueue `key` for HTTP fetch, removing any stale entry in `disk` so
    /// `disk ∩ http = ∅` always holds.
    pub(super) fn insert_http(&mut self, key: TileKey, priority: TilePriority) -> bool {
        self.disk.remove(&key);
        self.http.insert_or_update(key, priority)
    }

    pub(super) fn insert_unique(&mut self, key: TileKey, priority: TilePriority, retry_disk: bool) {
        if retry_disk {
            self.insert_disk(key, priority);
        } else {
            self.insert_http(key, priority);
        }
    }

    pub(super) fn push_http(&mut self, items: impl IntoIterator<Item = (TileKey, TilePriority)>) {
        for (key, priority) in items {
            self.insert_http(key, priority);
        }
    }

    pub(super) fn pop_disk(&mut self) -> Option<(TileKey, TilePriority)> {
        self.disk.pop()
    }

    pub(super) fn pop_http(&mut self) -> Option<(TileKey, TilePriority)> {
        self.http.pop()
    }

    /// Retain still-wanted / active-root entries in place across both stages.
    pub(super) fn retain(&mut self, mut keep: impl FnMut(&TileKey) -> bool) {
        self.http.retain(&mut keep);
        self.disk.retain(&mut keep);
    }

    #[cfg(test)]
    pub(super) fn contains_disk(&self, key: &TileKey) -> bool {
        self.disk.contains(key)
    }

    #[cfg(test)]
    pub(super) fn contains_http(&self, key: &TileKey) -> bool {
        self.http.contains(key)
    }

    #[cfg(test)]
    pub(super) fn is_disk_empty(&self) -> bool {
        self.disk.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::basemap::LiveBasemapSpec;

    #[test]
    fn insert_unique_and_retain_maintain_coarsest_first_tie_breaking() {
        let spec = LiveBasemapSpec::eox_sentinel2_cloudless();
        let mut queue = PrioritizedTileQueue::default();
        let k0 = spec.wm_key(0, 0, 0);
        let k1 = spec.wm_key(2, 1, 1);
        let k2 = spec.wm_key(1, 0, 0);

        assert!(queue.insert_or_update(k1, TilePriority::LEAF_DEFAULT));
        assert!(queue.insert_or_update(k0, TilePriority::PINNED_ROOT));
        assert!(queue.insert_or_update(k2, TilePriority::LEAF_DEFAULT));
        assert!(!queue.insert_or_update(k1, TilePriority::LEAF_DEFAULT));
        assert!(queue.contains(&k2));

        queue.retain(|k| *k != k2);
        assert!(!queue.contains(&k2));
        assert_eq!(queue.pop(), Some((k0, TilePriority::PINNED_ROOT)));
        assert_eq!(queue.pop(), Some((k1, TilePriority::LEAF_DEFAULT)));
        assert_eq!(queue.pop(), None);
    }

    #[test]
    fn pending_queues_prioritizes_root_then_coarse_ancestors_then_center_leaves_over_peripheral() {
        let spec = LiveBasemapSpec::eox_sentinel2_cloudless();
        let mut pending = PendingQueues::default();

        let root = spec.wm_key(0, 0, 0);
        let anc_center = spec.wm_key(4, 8, 8);
        let anc_outer = spec.wm_key(2, 0, 0);
        let center_z10 = spec.wm_key(10, 512, 512);
        let center_z9 = spec.wm_key(9, 256, 256);
        let peripheral_z8 = spec.wm_key(8, 2, 2);

        let r_center = TilePriority::dist_rank_from_dist_sq(25.0);
        let r_mid = TilePriority::dist_rank_from_dist_sq(500.0);
        let r_far = TilePriority::dist_rank_from_dist_sq(1.0e12);

        // Insert in worst-first order across both disk and http queues.
        for (key, prio) in [
            (peripheral_z8, TilePriority::leaf(r_far)),
            (center_z9, TilePriority::leaf(r_mid)),
            (center_z10, TilePriority::leaf(r_center)),
            (anc_outer, TilePriority::coarse_ancestor(r_far)),
            (anc_center, TilePriority::coarse_ancestor(r_center)),
            (root, TilePriority::PINNED_ROOT),
        ] {
            pending.insert_disk(key, prio);
        }

        let mut disk_order = Vec::new();
        while let Some((k, p)) = pending.pop_disk() {
            disk_order.push(k);
            pending.insert_http(k, p);
        }
        assert_eq!(
            disk_order,
            vec![
                root,
                anc_center,
                anc_outer,
                center_z10,
                center_z9,
                peripheral_z8,
            ],
            "disk queue must order root -> center-first coarse ancestors -> center z10/z9 ahead of peripheral z8"
        );

        // Dynamic reprioritization via insert_disk while resident in http must
        // keep the tile in http AND promote it to the front!
        assert!(!pending.insert_disk(peripheral_z8, TilePriority::coarse_ancestor(0)));
        assert!(!pending.contains_disk(&peripheral_z8));
        assert!(pending.contains_http(&peripheral_z8));

        let mut http_order = Vec::new();
        while let Some((k, _)) = pending.pop_http() {
            http_order.push(k);
        }
        assert_eq!(
            http_order,
            vec![
                root,
                peripheral_z8,
                anc_center,
                anc_outer,
                center_z10,
                center_z9,
            ]
        );
    }

    #[test]
    fn pending_queues_enforces_disk_http_disjointness() {
        let spec = LiveBasemapSpec::eox_sentinel2_cloudless();
        let mut pending = PendingQueues::default();
        let k0 = spec.wm_key(1, 0, 0);
        let k1 = spec.wm_key(1, 1, 0);
        let p = TilePriority::LEAF_DEFAULT;

        assert!(pending.insert_disk(k0, p));
        assert!(pending.contains_disk(&k0));
        assert!(!pending.contains_http(&k0));

        // Promoting to HTTP removes from disk and prevents bouncing back to disk.
        assert!(pending.insert_http(k0, p));
        assert!(!pending.contains_disk(&k0));
        assert!(pending.contains_http(&k0));
        assert!(!pending.insert_disk(k0, p));
        assert!(!pending.contains_disk(&k0));

        // Batch HTTP push also evicts any matching disk entry.
        assert!(pending.insert_disk(k1, p));
        pending.push_http([(k1, p)]);
        assert!(!pending.contains_disk(&k1));
        assert!(pending.contains_http(&k1));
        assert_eq!(pending.len(), 2);
    }

    fn assert_queue_invariants(queue: &PrioritizedTileQueue) {
        assert_eq!(
            queue.by_key.len(),
            queue.ordered.len(),
            "by_key and ordered must stay strictly 1:1"
        );
        for (&key, &priority) in &queue.by_key {
            assert!(
                queue.ordered.contains(&OrderedTileEntry { priority, key }),
                "missing OrderedTileEntry for key={key:?}"
            );
        }
    }

    #[test]
    fn prioritized_tile_queue_maintains_index_invariant_across_reprioritize_remove_retain_pop() {
        let spec = LiveBasemapSpec::eox_sentinel2_cloudless();
        let mut queue = PrioritizedTileQueue::default();
        let keys: Vec<TileKey> = (0..8u32).map(|x| spec.wm_key(6, x, 3)).collect();

        // Insert initial leaves.
        for (i, &k) in keys.iter().enumerate() {
            assert!(queue.insert_or_update(k, TilePriority::leaf((i as u32 + 1) * 100)));
            assert_queue_invariants(&queue);
        }
        // Re-inserting with identical priority is a no-op.
        assert!(!queue.insert_or_update(keys[0], TilePriority::leaf(100)));
        assert_queue_invariants(&queue);

        // Reprioritize upward (leaf -> coarse_ancestor -> PINNED_ROOT) and downward.
        assert!(!queue.insert_or_update(keys[5], TilePriority::coarse_ancestor(50)));
        assert_queue_invariants(&queue);
        assert!(!queue.insert_or_update(keys[5], TilePriority::PINNED_ROOT));
        assert_queue_invariants(&queue);
        assert!(!queue.insert_or_update(keys[5], TilePriority::leaf(999)));
        assert_queue_invariants(&queue);

        // update_priority_if_present on present and absent keys.
        queue.update_priority_if_present(&keys[2], TilePriority::coarse_ancestor(10));
        assert_queue_invariants(&queue);
        let absent = spec.wm_key(9, 1, 1);
        queue.update_priority_if_present(&absent, TilePriority::PINNED_ROOT);
        assert!(!queue.contains(&absent));
        assert_queue_invariants(&queue);

        // remove present and absent keys.
        assert!(queue.remove(&keys[1]));
        assert!(!queue.remove(&keys[1]));
        assert!(!queue.remove(&absent));
        assert_queue_invariants(&queue);

        // retain dropping odd x coordinates.
        queue.retain(|k| k.x.is_multiple_of(2));
        assert_queue_invariants(&queue);
        assert_eq!(queue.len(), 4); // x = 0, 2, 4, 6

        // Interleave pop with re-insert and reprioritize until completely empty.
        let first = queue.pop().expect("first pop");
        assert_eq!(first, (keys[2], TilePriority::coarse_ancestor(10)));
        assert_queue_invariants(&queue);

        assert!(queue.insert_or_update(keys[1], TilePriority::coarse_ancestor(5)));
        assert!(!queue.insert_or_update(keys[6], TilePriority::leaf(50)));
        assert_queue_invariants(&queue);

        let mut popped = Vec::new();
        while let Some(item) = queue.pop() {
            popped.push(item);
            assert_queue_invariants(&queue);
        }
        assert!(queue.is_empty());
        assert_eq!(queue.ordered.len(), 0);
        assert_eq!(popped.len(), 4);

        // Verify PendingQueues maintains both queues' index invariants and disjointness.
        let mut pending = PendingQueues::default();
        for &k in &keys[..4] {
            pending.insert_disk(k, TilePriority::leaf(200));
        }
        assert!(!pending.insert_disk(keys[0], TilePriority::coarse_ancestor(10)));
        assert!(pending.insert_http(keys[0], TilePriority::coarse_ancestor(5)));
        assert!(!pending.insert_disk(keys[0], TilePriority::PINNED_ROOT));
        pending.retain(|k| k.x != 3);
        assert_queue_invariants(&pending.disk);
        assert_queue_invariants(&pending.http);
        assert!(
            pending
                .disk
                .by_key
                .keys()
                .all(|k| !pending.http.contains(k))
        );
        while pending.pop_disk().is_some() {
            assert_queue_invariants(&pending.disk);
        }
        while pending.pop_http().is_some() {
            assert_queue_invariants(&pending.http);
        }
    }
}
