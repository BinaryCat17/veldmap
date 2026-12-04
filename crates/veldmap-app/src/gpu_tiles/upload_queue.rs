//! Bounded multi-producer GPU upload queue (`PendingUploads` / `UploadSender`)
//! enforcing `max_queued_bytes` on enqueue so minimized or throttled UI loops
//! never accumulate unbounded decoded tiles in CPU RAM.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use veldmap_core::sync::{CancelToken, lock_unpoisoned};
use veldmap_core::tile::{DecodedTile, SourceId, StreamKey, TileKey, TilePriority, TileScheme};

use super::gpu_cache::{GpuTileCache, UploadInsertOutcome};

/// Default per-frame upload byte budget (`4 MiB`).
pub(crate) const DEFAULT_UPLOAD_BYTE_BUDGET: usize = 4 * 1024 * 1024;

/// Default per-frame upload wall-clock budget (`2 ms`).
pub(crate) const DEFAULT_UPLOAD_TIME_BUDGET: Duration = Duration::from_millis(2);

/// Default CPU byte cap on decoded tiles buffered in [`PendingUploads`]
/// awaiting GPU upload (`64 MiB`).
const DEFAULT_MAX_QUEUED_UPLOAD_BYTES: usize = 64 * 1024 * 1024;

/// Error returned by [`UploadSender`] (`send_if_uncancelled`) after
/// `PendingUploads::close` shuts down the upload queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UploadChannelClosed;

impl fmt::Display for UploadChannelClosed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("GPU tile upload queue is closed")
    }
}

impl std::error::Error for UploadChannelClosed {}

/// Borrowed desired-tile collection passed into
/// [`PendingUploads::drain_and_upload`], supporting both unprioritized overlay
/// sets and center-first prioritized basemap/XYZ maps.
#[derive(Clone, Copy, Debug)]
pub enum WantedTileSet<'a> {
    Set(&'a HashSet<TileKey>),
    Prioritized(&'a HashMap<TileKey, TilePriority>),
}

impl WantedTileSet<'_> {
    fn priority_of(&self, key: &TileKey) -> Option<TilePriority> {
        match self {
            Self::Set(set) => set.contains(key).then_some(TilePriority::LEAF_DEFAULT),
            Self::Prioritized(map) => map.get(key).copied(),
        }
    }

    fn for_each_key(&self, mut f: impl FnMut(&TileKey, TilePriority)) {
        match self {
            Self::Set(set) => {
                for key in *set {
                    f(key, TilePriority::LEAF_DEFAULT);
                }
            }
            Self::Prioritized(map) => {
                for (key, &priority) in *map {
                    f(key, priority);
                }
            }
        }
    }
}

/// Parameters governing one frame's [`PendingUploads::drain_and_upload`] pass.
///
/// Pinned root streams are configured once via
/// [`PendingUploads::set_pinned_root_streams`] so enqueue-time overflow
/// shedding and drain-time pruning always share a single source of truth.
#[derive(Clone, Copy, Debug)]
pub struct UploadPassParams<'a> {
    /// Currently desired tile key sets/maps across all active layers (an empty
    /// slice skips `wanted` pruning; otherwise a non-pinned tile is kept if it
    /// appears in any set or is a useful ancestor finer than a wanted leaf's
    /// current VRAM carrier).
    pub wanted: &'a [WantedTileSet<'a>],
    /// Active-frame carrier keys protected from LRU eviction during upload.
    pub protected: Option<&'a HashSet<TileKey>>,
    pub byte_budget: usize,
    pub time_budget: Duration,
}

/// Summary of one frame's [`PendingUploads::drain_and_upload`] pass.
#[derive(Clone, Debug, Default)]
pub struct UploadBatchReport {
    pub uploaded: usize,
    pub evicted: usize,
    /// Total tiles still queued (`remaining_ready + deferred_protected`).
    pub remaining: usize,
    /// Tiles deferred solely by per-frame byte/time budgets (should request an
    /// immediate follow-up repaint).
    pub remaining_ready: usize,
    /// Tiles kept queued because active-frame protection blocked eviction (must
    /// NOT trigger an infinite idle repaint loop on its own).
    pub deferred_protected: usize,
    /// Largest single uploaded tile byte size observed per [`StreamKey`] in
    /// this pass so multi-band/multi-format streams sharing one `SourceId`
    /// never mis-weight each other's VRAM appetite.
    pub(crate) max_tile_bytes_by_stream: Vec<(StreamKey, usize)>,
}

impl UploadBatchReport {
    /// Return the largest single tile byte size uploaded for `stream` during
    /// this pass (`0` if no tile of `stream` was uploaded).
    pub(crate) fn max_tile_bytes_for_stream(&self, stream: StreamKey) -> usize {
        self.max_tile_bytes_by_stream
            .iter()
            .find_map(|&(key, bytes)| (key == stream).then_some(bytes))
            .unwrap_or(0)
    }

    fn record_stream_tile_bytes(&mut self, stream: StreamKey, byte_size: usize) {
        if let Some((_, max_bytes)) = self
            .max_tile_bytes_by_stream
            .iter_mut()
            .find(|(key, _)| *key == stream)
        {
            *max_bytes = (*max_bytes).max(byte_size);
        } else {
            self.max_tile_bytes_by_stream.push((stream, byte_size));
        }
    }
}

fn is_pinned_root(key: &TileKey, pinned_root_streams: &[StreamKey]) -> bool {
    // Harmonic PolarCap revisions (`decode_rev > 0`) are transient and must be
    // pruned when superseded instead of staying permanently pinned as roots.
    if matches!(key.scheme, TileScheme::PolarCap { .. }) && key.decode_rev > 0 {
        return false;
    }
    pinned_root_streams.contains(&key.stream_key()) && key.is_root_of(key.source)
}

fn collect_useful_upload_ancestors(
    wanted: &[WantedTileSet<'_>],
    cache_contains: &impl Fn(&TileKey) -> bool,
) -> HashMap<TileKey, TilePriority> {
    let mut useful: HashMap<TileKey, TilePriority> = HashMap::new();
    for set in wanted {
        set.for_each_key(|w, w_prio| {
            if cache_contains(w) {
                return;
            }
            let candidate = TilePriority::coarse_ancestor(w_prio.dist_rank);
            let mut cursor = w.parent();
            while let Some(cur) = cursor {
                if cache_contains(&cur) {
                    break;
                }
                match useful.entry(cur) {
                    std::collections::hash_map::Entry::Occupied(mut occ) => {
                        if *occ.get() <= candidate {
                            break;
                        }
                        *occ.get_mut() = occ.get().merge(candidate);
                    }
                    std::collections::hash_map::Entry::Vacant(vac) => {
                        vac.insert(candidate);
                    }
                }
                cursor = cur.parent();
            }
        });
    }
    useful
}

fn resolve_upload_priority(
    key: &TileKey,
    pinned_root_streams: &[StreamKey],
    wanted: &[WantedTileSet<'_>],
    cache_contains: &impl Fn(&TileKey) -> bool,
    useful_ancestors: &mut Option<HashMap<TileKey, TilePriority>>,
) -> Option<TilePriority> {
    if cache_contains(key) {
        return None;
    }
    let pinned_root = is_pinned_root(key, pinned_root_streams);
    if wanted.is_empty() {
        return Some(if pinned_root {
            TilePriority::PINNED_ROOT
        } else {
            TilePriority::LEAF_DEFAULT
        });
    }

    if pinned_root {
        return Some(TilePriority::PINNED_ROOT);
    }

    let mut direct: Option<TilePriority> = None;
    for set in wanted {
        if let Some(p) = set.priority_of(key) {
            direct = Some(match direct {
                Some(prev) => prev.merge(p),
                None => p,
            });
        }
    }
    if let Some(p) = direct {
        return Some(p);
    }

    // Ancestor retention grace: keep an already-decoded tile if it is a strict
    // ancestor of any currently wanted uncached tile AND strictly finer than
    // that wanted tile's current VRAM carrier, uploading it immediately as a
    // coarse ancestor to sharpen the viewport while finer leaves finish.
    let ancestors = useful_ancestors
        .get_or_insert_with(|| collect_useful_upload_ancestors(wanted, cache_contains));
    ancestors.get(key).copied()
}

struct SharedUploadQueue {
    closed: bool,
    queued: HashMap<TileKey, DecodedTile>,
    queued_bytes: usize,
    max_queued_bytes: usize,
    pinned_root_streams: Vec<StreamKey>,
}

impl SharedUploadQueue {
    fn new(max_queued_bytes: usize) -> Self {
        Self {
            closed: false,
            queued: HashMap::new(),
            queued_bytes: 0,
            max_queued_bytes,
            pinned_root_streams: vec![StreamKey::display(SourceId::BUNDLED_BASEMAP)],
        }
    }

    fn insert_and_bound(
        &mut self,
        key: TileKey,
        decoded: DecodedTile,
        to_drop: &mut Vec<DecodedTile>,
    ) {
        let pinned = is_pinned_root(&key, &self.pinned_root_streams);
        let added = decoded.byte_size();
        if !pinned && added > self.max_queued_bytes {
            to_drop.push(decoded);
            return;
        }
        if let Some(prev) = self.queued.insert(key, decoded) {
            self.queued_bytes = self.queued_bytes.saturating_sub(prev.byte_size());
            to_drop.push(prev);
        }
        self.queued_bytes = self.queued_bytes.saturating_add(added);
        self.enforce_cap(to_drop);
    }

    fn remove_key(&mut self, key: &TileKey) -> Option<DecodedTile> {
        let removed = self.queued.remove(key)?;
        self.queued_bytes = self.queued_bytes.saturating_sub(removed.byte_size());
        Some(removed)
    }

    fn retain_keys(
        &mut self,
        mut keep: impl FnMut(&TileKey, &[StreamKey]) -> bool,
        to_drop: &mut Vec<DecodedTile>,
    ) {
        let pinned = &self.pinned_root_streams;
        let keys_to_remove: Vec<TileKey> = self
            .queued
            .keys()
            .copied()
            .filter(|k| !keep(k, pinned))
            .collect();
        for key in keys_to_remove {
            if let Some(tile) = self.remove_key(&key) {
                to_drop.push(tile);
            }
        }
    }

    fn enforce_cap(&mut self, to_drop: &mut Vec<DecodedTile>) {
        if self.queued_bytes <= self.max_queued_bytes {
            return;
        }
        // Drop finest non-pinned tiles first so coarsest carriers and pinned
        // roots always survive bursts from fast SSD/COG decode workers.
        let mut candidates: Vec<TileKey> = self
            .queued
            .keys()
            .copied()
            .filter(|k| !is_pinned_root(k, &self.pinned_root_streams))
            .collect();
        candidates.sort_by_key(|k| Reverse(k.coarsest_first_key()));
        for key in candidates {
            if self.queued_bytes <= self.max_queued_bytes {
                break;
            }
            if let Some(tile) = self.remove_key(&key) {
                to_drop.push(tile);
            }
        }
    }
}

/// Cloneable producer handle that enqueues decoded tiles directly into the
/// byte-bounded upload queue, shedding finest non-pinned tiles immediately on
/// overflow so stalled or minimized UI loops cannot leak unbounded RAM.
#[derive(Clone)]
pub struct UploadSender {
    shared: Arc<Mutex<SharedUploadQueue>>,
}

impl UploadSender {
    fn send_inner(
        &self,
        item: (TileKey, DecodedTile),
        cancel: Option<&CancelToken>,
    ) -> Result<bool, UploadChannelClosed> {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Ok(false);
        }
        let (key, decoded) = item;
        let mut to_drop = Vec::new();
        let outcome = {
            let mut state = lock_unpoisoned(&self.shared);
            if state.closed {
                to_drop.push(decoded);
                Err(UploadChannelClosed)
            } else if cancel.is_some_and(CancelToken::is_cancelled) {
                to_drop.push(decoded);
                Ok(false)
            } else {
                state.insert_and_bound(key, decoded, &mut to_drop);
                Ok(true)
            }
        };
        drop(to_drop);
        outcome
    }

    /// Submit a decoded tile for GPU upload only if `cancel` has not been
    /// triggered (checked both before and under the queue lock so concurrent
    /// `cancel + clear_source` reloads cannot be raced by stale workers).
    ///
    /// Returns `Ok(true)` if admitted, `Ok(false)` if cancelled, or
    /// `Err(UploadChannelClosed)` once [`PendingUploads::close`] has run.
    pub(crate) fn send_if_uncancelled(
        &self,
        item: (TileKey, DecodedTile),
        cancel: &CancelToken,
    ) -> Result<bool, UploadChannelClosed> {
        self.send_inner(item, Some(cancel))
    }

    /// Submit a decoded tile for GPU upload.
    ///
    /// Returns `Err(UploadChannelClosed)` once `PendingUploads::close` has
    /// been called; otherwise admits the tile under `max_queued_bytes`
    /// (evicting finest non-pinned tiles outside the lock if needed).
    #[cfg(any(test, feature = "test-support"))]
    pub fn send(&self, item: (TileKey, DecodedTile)) -> Result<(), UploadChannelClosed> {
        self.send_inner(item, None).map(|_| ())
    }
}

/// Byte-capped, coarsest-first budgeted GPU tile upload queue shared with
/// background decode producers via [`UploadSender`].
pub struct PendingUploads {
    shared: Arc<Mutex<SharedUploadQueue>>,
}

impl Default for PendingUploads {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for PendingUploads {
    fn drop(&mut self) {
        self.close();
    }
}

impl PendingUploads {
    /// Create a new upload queue bounded by `DEFAULT_MAX_QUEUED_UPLOAD_BYTES`
    /// (64 MiB).
    pub fn new() -> Self {
        Self::with_max_queued_bytes(DEFAULT_MAX_QUEUED_UPLOAD_BYTES)
    }

    /// Create a new upload queue with an explicit CPU queued byte ceiling
    /// enforced immediately on producer enqueue.
    pub(crate) fn with_max_queued_bytes(max_queued_bytes: usize) -> Self {
        Self {
            shared: Arc::new(Mutex::new(SharedUploadQueue::new(max_queued_bytes))),
        }
    }

    /// Clone a producer sender for a background tile worker or decode pool.
    /// Returns `None` once `Self::close` has been called.
    pub fn sender(&self) -> Option<UploadSender> {
        let state = lock_unpoisoned(&self.shared);
        (!state.closed).then(|| UploadSender {
            shared: Arc::clone(&self.shared),
        })
    }

    /// Update the set of active streams whose coarsest root tiles stay pinned
    /// against enqueue-time overflow shedding and `drain_and_upload` pruning.
    pub fn set_pinned_root_streams(&self, streams: &[StreamKey]) {
        let mut to_drop = Vec::new();
        {
            let mut state = lock_unpoisoned(&self.shared);
            if !state.closed {
                state.pinned_root_streams.clear();
                state.pinned_root_streams.extend_from_slice(streams);
                state.enforce_cap(&mut to_drop);
            }
        }
        drop(to_drop);
    }

    /// Close the upload queue and release all queued payloads during
    /// deterministic shutdown so background producers exit promptly on send.
    pub(crate) fn close(&mut self) {
        let drained: Vec<DecodedTile> = {
            let mut state = lock_unpoisoned(&self.shared);
            state.closed = true;
            state.queued_bytes = 0;
            state.queued.drain().map(|(_, tile)| tile).collect()
        };
        drop(drained);
    }

    /// Total CPU bytes currently buffered across queued decoded tiles.
    #[cfg(test)]
    pub(crate) fn queued_bytes(&self) -> usize {
        lock_unpoisoned(&self.shared).queued_bytes
    }

    /// Return whether `key` is currently decoded and waiting for GPU upload.
    pub fn contains(&self, key: &TileKey) -> bool {
        lock_unpoisoned(&self.shared).queued.contains_key(key)
    }

    /// Snapshot all currently queued [`TileKey`]s under a single lock so
    /// callers can reconcile background providers without nesting provider
    /// mutexes over [`SharedUploadQueue`].
    pub fn queued_keys_snapshot(&self) -> HashSet<TileKey> {
        lock_unpoisoned(&self.shared)
            .queued
            .keys()
            .copied()
            .collect()
    }

    /// Count queued decoded tiles belonging to `source`.
    #[cfg(test)]
    pub(crate) fn count_for_source(&self, source: SourceId) -> usize {
        lock_unpoisoned(&self.shared)
            .queued
            .keys()
            .filter(|k| k.source == source)
            .count()
    }

    /// Discard any queued decoded tiles belonging to `source`.
    pub(crate) fn clear_source(&mut self, source: SourceId) {
        self.clear_where(|key| key.source == source);
    }

    /// Discard any queued decoded tiles (including previously pinned roots)
    /// belonging to `(source, spec)` (exact `decode_rev` match).
    pub(crate) fn clear_stream_spec(
        &mut self,
        source: SourceId,
        spec: veldmap_core::tile::TileStreamSpec,
    ) {
        self.clear_where(|key| key.source == source && key.stream_spec() == spec);
    }

    /// Discard any queued decoded tiles matching `predicate`.
    pub(crate) fn clear_where<F>(&mut self, mut predicate: F)
    where
        F: FnMut(&TileKey) -> bool,
    {
        let mut to_drop = Vec::new();
        {
            let mut state = lock_unpoisoned(&self.shared);
            state.retain_keys(|k, _| !predicate(k), &mut to_drop);
        }
        drop(to_drop);
    }

    fn prune_and_plan_upload_order_with(
        &mut self,
        wanted: &[WantedTileSet<'_>],
        cache_contains: impl Fn(&TileKey) -> bool,
    ) -> Vec<TileKey> {
        let mut to_drop = Vec::new();
        let order: Vec<TileKey> = {
            let mut state = lock_unpoisoned(&self.shared);
            if state.closed || state.queued.is_empty() {
                return Vec::new();
            }

            let mut priorities: HashMap<TileKey, TilePriority> =
                HashMap::with_capacity(state.queued.len());
            let mut useful_ancestors: Option<HashMap<TileKey, TilePriority>> = None;
            state.retain_keys(
                |key, pinned| {
                    if let Some(prio) = resolve_upload_priority(
                        key,
                        pinned,
                        wanted,
                        &cache_contains,
                        &mut useful_ancestors,
                    ) {
                        priorities.insert(*key, prio);
                        true
                    } else {
                        false
                    }
                },
                &mut to_drop,
            );
            state.enforce_cap(&mut to_drop);

            let mut keys: Vec<(TilePriority, TileKey)> = state
                .queued
                .keys()
                .copied()
                .map(|k| (priorities.get(&k).copied().unwrap_or_default(), k))
                .collect();
            keys.sort_by_key(|&(prio, key)| prio.order_key(key));
            keys.into_iter().map(|(_, k)| k).collect()
        };
        drop(to_drop);
        order
    }

    /// Prune cached/unwanted tiles (retaining roots configured via
    /// [`Self::set_pinned_root_streams`] and already-decoded ancestors finer
    /// than current VRAM carriers), enforce `max_queued_bytes`, and upload in
    /// priority order (pinned root -> center-first coarse ancestors ->
    /// center-first leaves) within `(byte_budget, time_budget)` while
    /// protecting active-frame carriers and guaranteeing `>= 1` tile per frame
    /// whenever an admissible tile is queued.
    pub fn drain_and_upload(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        cache: &mut GpuTileCache,
        params: UploadPassParams<'_>,
    ) -> UploadBatchReport {
        let order = self.prune_and_plan_upload_order_with(params.wanted, |k| cache.contains(k));

        if order.is_empty() {
            return UploadBatchReport::default();
        }

        self.upload_ordered_tiles(device, queue, cache, &params, order)
    }

    fn upload_ordered_tiles(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        cache: &mut GpuTileCache,
        params: &UploadPassParams<'_>,
        order: Vec<TileKey>,
    ) -> UploadBatchReport {
        let start = Instant::now();
        let mut report = UploadBatchReport::default();
        let mut bytes_uploaded = 0usize;

        for key in order {
            // Anti-starvation: always upload at least 1 admissible tile per frame.
            if report.uploaded >= 1
                && (bytes_uploaded >= params.byte_budget || start.elapsed() >= params.time_budget)
            {
                break;
            }
            let decoded = {
                let mut state = lock_unpoisoned(&self.shared);
                state.remove_key(&key)
            };
            let Some(decoded) = decoded else {
                continue;
            };
            if cache.contains(&key) {
                continue;
            }

            let is_protected = |k: &TileKey| params.protected.is_some_and(|set| set.contains(k));
            match cache.upload_and_insert_protecting(device, queue, key, &decoded, is_protected) {
                UploadInsertOutcome::Inserted {
                    tile,
                    evicted: ev_count,
                } => {
                    bytes_uploaded = bytes_uploaded.saturating_add(tile.byte_size);
                    report.evicted = report.evicted.saturating_add(ev_count);
                    report.uploaded += 1;
                    report.record_stream_tile_bytes(key.stream_key(), tile.byte_size);
                }
                UploadInsertOutcome::RefusedByProtection => {
                    let mut to_drop = Vec::new();
                    let retained = {
                        let mut state = lock_unpoisoned(&self.shared);
                        if !state.closed && !state.queued.contains_key(&key) {
                            state.insert_and_bound(key, decoded, &mut to_drop);
                            state.queued.contains_key(&key)
                        } else {
                            to_drop.push(decoded);
                            false
                        }
                    };
                    drop(to_drop);
                    if retained {
                        report.deferred_protected += 1;
                    }
                }
                UploadInsertOutcome::Rejected => {}
            }
        }

        report.remaining = lock_unpoisoned(&self.shared).queued.len();
        report.remaining_ready = report.remaining.saturating_sub(report.deferred_protected);
        report
    }
}

#[cfg(test)]
#[path = "upload_queue_tests.rs"]
mod tests;
