//! Shared overlay runtime handles, scheduler reconciliation helpers, and
//! [`DecodeContext`] construction.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use veldmap_core::budget::{DecodeBudgetTracker, MemoryBudget};
use veldmap_core::sync::{CancelToken, PauseGate, Wakeup, lock_unpoisoned};
use veldmap_core::tile::{DecodedTile, SourceId, StreamKey, TileKey, TileStreamSpec};
use veldmap_net::{CatalogProvider, CogHeaderCache, NetContext, StacItemFlightCache};
use veldmap_raster::{
    AdmittedPass, AdmittedTile, DecodeContext, DecodeJob, DecodePoolHandle, PyramidMeta,
    SharedChunkCache, SubmitError, TileFailureOutcome, TileScheduler,
};
use veldmap_storage::{DiskTileKey, LocalFingerprintCache, TileDiskCache};

use crate::gpu_tiles::{GpuTileCache, PendingUploads, UploadSender};
use crate::tile_writer::TileWriteHandle;

use super::catalog_registry::CatalogProviderRegistry;

/// Backoff window applied when a decode lane queue is saturated (`SubmitError::Full`)
/// so the UI retries cleanly without spinning at 100% CPU.
const SUBMIT_BACKOFF_DELAY: Duration = Duration::from_millis(50);

/// Maximum concurrent asynchronous remote COG pointwise prefetch tasks spawned
/// onto [`NetContext`] so zooming into remote scenes applies bounded
/// backpressure instead of spawning unbounded Tokio / SQLite blocking tasks.
const MAX_REMOTE_PREFETCH_IN_FLIGHT: usize = 96;

/// Bounded entry cap for the in-memory LRU cache of disk-decoded hover tiles.
const HOVER_DISK_TILE_CACHE_MAX_ENTRIES: usize = 16;

/// Bounded byte cap (`16 MiB`) for the in-memory LRU cache of disk-decoded hover tiles.
const HOVER_DISK_TILE_CACHE_MAX_BYTES: usize = 16 * 1024 * 1024;

/// Maximum per-`(SourceId, TileStreamSpec)` pyramid level hints retained.
const HOVER_DISK_LEVEL_HINT_MAX_ENTRIES: usize = 128;

struct HoverDiskTileEntry {
    source_id: SourceId,
    key: DiskTileKey,
    tile: Arc<DecodedTile>,
    bytes: usize,
}

#[derive(Default)]
struct HoverDiskTileCacheInner {
    /// LRU order: oldest entry at index `0`, most-recently-used at the back.
    entries: Vec<HoverDiskTileEntry>,
    total_bytes: usize,
    /// Last-hit cached pyramid level per `(SourceId, TileStreamSpec)` so
    /// subsequent hover probes inside a coarse overview tile check RAM LRU
    /// before querying SQLite for missing finer levels `0..level`.
    level_hints: HashMap<(SourceId, TileStreamSpec), u8>,
    #[cfg(test)]
    ram_hits: u64,
    #[cfg(test)]
    disk_inserts: u64,
}

/// Thread-safe bounded LRU cache (`<= 16` tiles and `<= 16 MiB`) of mip0
/// [`DecodedTile`]s loaded from [`TileDiskCache`] during hover probing.
#[derive(Default)]
struct HoverDiskTileCache {
    inner: Mutex<HoverDiskTileCacheInner>,
}

impl HoverDiskTileCache {
    fn get(&self, key: &DiskTileKey) -> Option<Arc<DecodedTile>> {
        let mut guard = lock_unpoisoned(&self.inner);
        let pos = guard.entries.iter().position(|e| e.key == *key)?;
        let last = guard.entries.len() - 1;
        if pos != last {
            let entry = guard.entries.remove(pos);
            guard.entries.push(entry);
        }
        #[cfg(test)]
        {
            guard.ram_hits = guard.ram_hits.saturating_add(1);
        }
        Some(Arc::clone(&guard.entries[last].tile))
    }

    fn insert(
        &self,
        source_id: SourceId,
        spec: TileStreamSpec,
        key: DiskTileKey,
        tile: Arc<DecodedTile>,
        level: u8,
    ) {
        let mut guard = lock_unpoisoned(&self.inner);
        if guard.level_hints.len() >= HOVER_DISK_LEVEL_HINT_MAX_ENTRIES
            && !guard.level_hints.contains_key(&(source_id, spec))
        {
            guard.level_hints.clear();
        }
        guard.level_hints.insert((source_id, spec), level);
        #[cfg(test)]
        {
            guard.disk_inserts = guard.disk_inserts.saturating_add(1);
        }

        if let Some(pos) = guard.entries.iter().position(|e| e.key == key) {
            let old = guard.entries.remove(pos);
            guard.total_bytes = guard.total_bytes.saturating_sub(old.bytes);
        }
        let bytes = tile.data().len();
        if bytes > HOVER_DISK_TILE_CACHE_MAX_BYTES {
            return;
        }
        while !guard.entries.is_empty()
            && (guard.entries.len() >= HOVER_DISK_TILE_CACHE_MAX_ENTRIES
                || guard.total_bytes.saturating_add(bytes) > HOVER_DISK_TILE_CACHE_MAX_BYTES)
        {
            let evicted = guard.entries.remove(0);
            guard.total_bytes = guard.total_bytes.saturating_sub(evicted.bytes);
        }
        guard.total_bytes = guard.total_bytes.saturating_add(bytes);
        guard.entries.push(HoverDiskTileEntry {
            source_id,
            key,
            tile,
            bytes,
        });
    }

    fn level_hint(&self, source_id: SourceId, spec: TileStreamSpec) -> Option<u8> {
        lock_unpoisoned(&self.inner)
            .level_hints
            .get(&(source_id, spec))
            .copied()
    }

    fn set_level_hint(&self, source_id: SourceId, spec: TileStreamSpec, level: u8) {
        let mut guard = lock_unpoisoned(&self.inner);
        if guard.level_hints.len() >= HOVER_DISK_LEVEL_HINT_MAX_ENTRIES
            && !guard.level_hints.contains_key(&(source_id, spec))
        {
            guard.level_hints.clear();
        }
        guard.level_hints.insert((source_id, spec), level);
    }

    fn note_arrived_level(&self, source_id: SourceId, spec: TileStreamSpec, level: u8) {
        let mut guard = lock_unpoisoned(&self.inner);
        if let Some(hint) = guard.level_hints.get_mut(&(source_id, spec))
            && level < *hint
        {
            *hint = level;
        }
    }

    fn invalidate_source(&self, source_id: SourceId) {
        let mut guard = lock_unpoisoned(&self.inner);
        guard.entries.retain(|e| e.source_id != source_id);
        guard.total_bytes = guard.entries.iter().map(|e| e.bytes).sum();
        guard.level_hints.retain(|&(src, _), _| src != source_id);
    }

    fn invalidate_stream_rev(&self, stream_key: StreamKey, decode_rev: u32) {
        let mut guard = lock_unpoisoned(&self.inner);
        guard.entries.retain(|e| {
            !(e.source_id == stream_key.source
                && e.key.band == stream_key.band
                && e.key.format == stream_key.format
                && e.key.decode_rev == decode_rev)
        });
        guard.total_bytes = guard.entries.iter().map(|e| e.bytes).sum();
        guard.level_hints.retain(|&(src, spec), _| {
            !(src == stream_key.source
                && spec.band == stream_key.band
                && spec.format == stream_key.format
                && spec.decode_rev == decode_rev)
        });
    }

    fn clear(&self) {
        let mut guard = lock_unpoisoned(&self.inner);
        guard.entries.clear();
        guard.total_bytes = 0;
        guard.level_hints.clear();
    }

    #[cfg(test)]
    fn stats(&self) -> (usize, usize, u64, u64) {
        let guard = lock_unpoisoned(&self.inner);
        (
            guard.entries.len(),
            guard.total_bytes,
            guard.ram_hits,
            guard.disk_inserts,
        )
    }
}

/// RAII permit bounding concurrent remote COG pointwise prefetch tasks.
pub(super) struct RemotePrefetchPermit {
    runtime: Arc<OverlayRuntime>,
}

impl Drop for RemotePrefetchPermit {
    fn drop(&mut self) {
        self.runtime
            .remote_prefetch_in_flight
            .fetch_sub(1, Ordering::AcqRel);
        if self
            .runtime
            .remote_prefetch_saturated
            .swap(false, Ordering::AcqRel)
        {
            self.runtime.request_reschedule();
        }
    }
}

/// Internal runtime subsystems wired into [`OverlayRuntime::new`].
pub(super) struct OverlayRuntimeDeps {
    pub(super) budget: MemoryBudget,
    pub(super) disk_cache: Option<Arc<TileDiskCache>>,
    pub(super) tile_writer: Option<TileWriteHandle>,
    pub(super) net: Option<Arc<NetContext>>,
    pub(super) cog_header_cache: Option<Arc<dyn CogHeaderCache>>,
    pub(super) fast_pool: DecodePoolHandle,
    pub(super) bulk_pool: DecodePoolHandle,
    pub(super) remote_pool: DecodePoolHandle,
    pub(super) done_tx: UploadSender,
    pub(super) wakeup: Wakeup,
    pub(super) shutdown: CancelToken,
}

/// Shared runtime dependencies for overlay scheduling, decoding, caching, and
/// wakeups. Held behind `Arc` so worker closures and helpers stay concise.
pub(super) struct OverlayRuntime {
    pub(super) budget: MemoryBudget,
    pub(super) chunk_cache: Arc<SharedChunkCache>,
    pub(super) budget_tracker: Arc<DecodeBudgetTracker>,
    pub(super) fingerprint_cache: Arc<LocalFingerprintCache>,
    scheduler: Mutex<TileScheduler>,
    flight_rev: AtomicU64,
    workspace_epoch: AtomicU64,
    item_flight_cache: StacItemFlightCache,
    next_refresh_open_id: AtomicU64,
    source_write_tokens: Mutex<HashMap<SourceId, (u64, CancelToken)>>,
    next_write_gen: AtomicU64,
    pub(super) disk_cache: Option<Arc<TileDiskCache>>,
    hover_disk_tiles: HoverDiskTileCache,
    pub(super) tile_writer: Option<TileWriteHandle>,
    net: Option<Arc<NetContext>>,
    cog_header_cache: Option<Arc<dyn CogHeaderCache>>,
    catalog_providers: Mutex<CatalogProviderRegistry>,
    pub(super) fast_pool: DecodePoolHandle,
    pub(super) bulk_pool: DecodePoolHandle,
    pub(super) remote_pool: DecodePoolHandle,
    pub(super) done_tx: UploadSender,
    pub(super) wakeup: Wakeup,
    pub(super) shutdown: CancelToken,
    auto_stream_pause: PauseGate,
    reschedule_needed: AtomicBool,
    submit_backoff_until: Mutex<Option<Instant>>,
    remote_prefetch_in_flight: AtomicUsize,
    remote_prefetch_saturated: AtomicBool,
}

impl OverlayRuntime {
    pub(super) fn new(deps: OverlayRuntimeDeps) -> Self {
        let OverlayRuntimeDeps {
            budget,
            disk_cache,
            tile_writer,
            net,
            cog_header_cache,
            fast_pool,
            bulk_pool,
            remote_pool,
            done_tx,
            wakeup,
            shutdown,
        } = deps;
        let auto_stream_pause = PauseGate::new(shutdown.clone());
        Self {
            budget,
            chunk_cache: Arc::new(SharedChunkCache::new(budget.decoded_chunk_cache_bytes)),
            budget_tracker: Arc::new(DecodeBudgetTracker::new(budget.decode_working_bytes)),
            fingerprint_cache: Arc::new(LocalFingerprintCache::new()),
            scheduler: Mutex::new(TileScheduler::default()),
            flight_rev: AtomicU64::new(1),
            workspace_epoch: AtomicU64::new(1),
            item_flight_cache: StacItemFlightCache::new(),
            next_refresh_open_id: AtomicU64::new(1 << 63),
            source_write_tokens: Mutex::new(HashMap::new()),
            next_write_gen: AtomicU64::new(1),
            disk_cache,
            hover_disk_tiles: HoverDiskTileCache::default(),
            tile_writer,
            net,
            cog_header_cache,
            catalog_providers: Mutex::new(CatalogProviderRegistry::new()),
            fast_pool,
            bulk_pool,
            remote_pool,
            done_tx,
            wakeup,
            shutdown,
            auto_stream_pause,
            reschedule_needed: AtomicBool::new(false),
            submit_backoff_until: Mutex::new(None),
            remote_prefetch_in_flight: AtomicUsize::new(0),
            remote_prefetch_saturated: AtomicBool::new(false),
        }
    }

    /// Current monotonic workspace epoch used to fence STAC item refreshes
    /// and in-flight opens across workspace clears.
    pub(super) fn workspace_epoch(&self) -> u64 {
        self.workspace_epoch.load(Ordering::Acquire)
    }

    /// Advance the monotonic workspace epoch (called on `OverlayManager::clear_all`)
    /// and return the new epoch value.
    pub(super) fn bump_workspace_epoch(&self) -> u64 {
        self.hover_disk_tiles.clear();
        self.workspace_epoch
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1)
    }

    /// Look up a mip0 disk-cached hover tile in the bounded in-memory LRU cache.
    pub(super) fn get_hover_disk_tile(&self, key: &DiskTileKey) -> Option<Arc<DecodedTile>> {
        self.hover_disk_tiles.get(key)
    }

    /// Insert a decoded mip0 disk-cached hover tile into the bounded in-memory
    /// LRU cache and update its per-stream last-hit pyramid level hint.
    pub(super) fn insert_hover_disk_tile(
        &self,
        source_id: SourceId,
        spec: TileStreamSpec,
        key: DiskTileKey,
        tile: Arc<DecodedTile>,
        level: u8,
    ) {
        self.hover_disk_tiles
            .insert(source_id, spec, key, tile, level);
    }

    /// Read the per-stream last-hit pyramid level hint for hover disk-cache lookup.
    pub(super) fn hover_disk_tile_level_hint(
        &self,
        source_id: SourceId,
        spec: TileStreamSpec,
    ) -> Option<u8> {
        self.hover_disk_tiles.level_hint(source_id, spec)
    }

    /// Update the per-stream last-hit pyramid level hint after a RAM LRU hit.
    pub(super) fn set_hover_disk_tile_level_hint(
        &self,
        source_id: SourceId,
        spec: TileStreamSpec,
        level: u8,
    ) {
        self.hover_disk_tiles.set_level_hint(source_id, spec, level);
    }

    /// Clear all cached hover disk tiles and per-stream level hints.
    pub(super) fn clear_hover_disk_tiles(&self) {
        self.hover_disk_tiles.clear();
    }

    #[cfg(test)]
    pub(super) fn hover_disk_tile_stats(&self) -> (usize, usize, u64, u64) {
        self.hover_disk_tiles.stats()
    }

    /// Shared workspace [`StacItemFlightCache`] coalescing `401`/`403` STAC
    /// item refreshes across opens, live streaming jobs, Click-to-Inspect,
    /// analytics, and GeoTIFF export.
    pub(super) fn item_flight_cache(&self) -> &StacItemFlightCache {
        &self.item_flight_cache
    }

    /// Allocate a unique `DecodeJobKey::Open` identifier in the high-bit
    /// refresh namespace so live `401`/`403` COG reopens on `remote_pool`
    /// never collide with `RemoteOpenTracker` open IDs.
    pub(super) fn alloc_refresh_open_id(&self) -> u64 {
        self.next_refresh_open_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Clone the [`NetContext`], if initialized (`None` only in `--offline` air-gap mode).
    pub(super) fn net(&self) -> Option<Arc<NetContext>> {
        self.net.clone()
    }

    /// Clone the shared persistent [`CogHeaderCache`] (`cog_headers` in
    /// `catalog.sqlite3`), populated even when [`Self::net`] is `None` in
    /// `--offline` air-gap mode.
    pub(super) fn cog_header_cache(&self) -> Option<Arc<dyn CogHeaderCache>> {
        self.cog_header_cache.clone()
    }

    /// Resolve the [`CatalogProvider`] registered for `sensor_profile_id`
    /// (falling back to the default provider when `None`).
    pub(super) fn resolve_catalog_provider(
        &self,
        sensor_profile_id: Option<&str>,
    ) -> Option<Arc<dyn CatalogProvider>> {
        lock_unpoisoned(&self.catalog_providers).resolve(sensor_profile_id)
    }

    /// Register (or replace) a [`CatalogProvider`] under explicit sensor profile
    /// identifier `id` and trigger a reschedule.
    pub(super) fn register_catalog_provider(
        &self,
        id: impl Into<String>,
        provider: Arc<dyn CatalogProvider>,
    ) {
        lock_unpoisoned(&self.catalog_providers).register(id, provider);
        self.request_reschedule();
    }

    /// Return `true` when Offline Mode is active or no [`NetContext`] is attached.
    pub(super) fn is_offline(&self) -> bool {
        self.net().is_none_or(|net| net.is_offline())
    }

    /// Return `true` when ephemeral `Pause / Metered` background auto-streaming
    /// is engaged.
    pub(super) fn is_auto_stream_paused(&self) -> bool {
        self.auto_stream_pause.is_paused()
    }

    /// Return `true` when background remote auto-streaming (camera-driven tile
    /// prefetch, mosaics, remote timeline epochs, and background band stats)
    /// must be halted due to either hard Offline Mode or ephemeral
    /// `Pause / Metered`.
    pub(super) fn is_auto_streaming_halted(&self) -> bool {
        self.is_offline() || self.is_auto_stream_paused()
    }

    /// Toggle ephemeral `Pause / Metered` background auto-streaming, cancelling
    /// the current background auto-stream token immediately when pausing or
    /// swapping in a fresh child of `shutdown` when resuming. Returns `true` if
    /// the paused state changed.
    pub(super) fn set_auto_stream_paused(&self, paused: bool) -> bool {
        self.auto_stream_pause.set_paused(paused)
    }

    /// Atomically snapshot the active background auto-streaming [`CancelToken`]
    /// iff not currently paused.
    pub(super) fn active_auto_stream_token(&self) -> Option<CancelToken> {
        self.auto_stream_pause.active_token()
    }

    /// Snapshot the current background auto-streaming [`CancelToken`]
    /// unconditionally (already cancelled while paused).
    pub(super) fn auto_stream_cancel_token(&self) -> CancelToken {
        self.auto_stream_pause.current_token()
    }

    /// Return the current online [`NetContext`], or a descriptive user-facing
    /// error when offline mode is active or networking is unavailable.
    ///
    /// Strictly Offline-Mode-only (never checks `auto_stream_paused`) so
    /// explicit user actions (Click-to-Inspect, STAC Search, Analytics, GeoTIFF
    /// Export, Open Remote URL) remain unblocked on metered connections.
    pub(super) fn online_net(&self) -> Result<Arc<NetContext>, String> {
        let Some(net) = self.net() else {
            return Err("Offline Mode is enabled".to_owned());
        };
        if net.is_offline() {
            return Err("Offline Mode is enabled".to_owned());
        }
        Ok(net)
    }

    /// Return the current source-scoped `(write_gen, cancel_token)` pair for
    /// `TileWriteWorker` commits, allocating a fresh child of `self.shutdown`
    /// on first use or after a source purge/reload.
    pub(super) fn write_token_for_source(&self, source_id: SourceId) -> (u64, CancelToken) {
        let mut map = lock_unpoisoned(&self.source_write_tokens);
        if let Some((write_gen, tok)) = map.get(&source_id) {
            return (*write_gen, tok.clone());
        }
        let write_gen = self.tile_writer.as_ref().map_or_else(
            || self.next_write_gen.fetch_add(1, Ordering::Relaxed),
            TileWriteHandle::alloc_write_gen,
        );
        let tok = self.shutdown.child_token();
        map.insert(source_id, (write_gen, tok.clone()));
        (write_gen, tok)
    }

    /// Attempt to acquire a bounded remote pointwise prefetch slot.
    pub(super) fn try_acquire_remote_prefetch(self: &Arc<Self>) -> Option<RemotePrefetchPermit> {
        let mut cur = self.remote_prefetch_in_flight.load(Ordering::Acquire);
        loop {
            if cur >= MAX_REMOTE_PREFETCH_IN_FLIGHT {
                self.remote_prefetch_saturated
                    .store(true, Ordering::Release);
                return None;
            }
            match self.remote_prefetch_in_flight.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Some(RemotePrefetchPermit {
                        runtime: Arc::clone(self),
                    });
                }
                Err(actual) => cur = actual,
            }
        }
    }

    /// Select the decode pool honoring pool isolation (`remote_pool` for
    /// remote sources so HTTP I/O can never stall local `fast_pool` decodes).
    pub(super) fn pool_for_source(&self, is_remote: bool) -> &DecodePoolHandle {
        if is_remote {
            &self.remote_pool
        } else {
            &self.fast_pool
        }
    }

    /// Build a [`DecodeContext`] borrowing this runtime's shared chunk cache,
    /// decode working-memory tracker, budget, and the caller's `cancel` token.
    pub(super) fn decode_context<'a>(&'a self, cancel: &'a CancelToken) -> DecodeContext<'a> {
        self.decode_context_with_nodata(cancel, veldmap_core::tile::NodataOverride::Source)
    }

    /// Build a [`DecodeContext`] with an explicit decode-time
    /// [`veldmap_core::tile::NodataOverride`].
    pub(super) fn decode_context_with_nodata<'a>(
        &'a self,
        cancel: &'a CancelToken,
        nodata_override: veldmap_core::tile::NodataOverride,
    ) -> DecodeContext<'a> {
        DecodeContext {
            chunk_cache: &self.chunk_cache,
            budget_tracker: &self.budget_tracker,
            budget: &self.budget,
            cancel,
            nodata_override: nodata_override.sanitized(),
        }
    }

    pub(super) fn request_reschedule(&self) {
        self.reschedule_needed.store(true, Ordering::Release);
        (self.wakeup)();
    }

    fn arm_submit_backoff(&self) -> bool {
        let now = Instant::now();
        let mut until = lock_unpoisoned(&self.submit_backoff_until);
        let was_idle = until.is_none_or(|prev| prev <= now);
        let next = now + SUBMIT_BACKOFF_DELAY;
        *until = Some(until.map_or(next, |prev| prev.min(next)));
        was_idle
    }

    pub(super) fn note_submit_backoff(&self) {
        // Wake an idle UI loop once per backoff window so background pool
        // rejections (e.g. remote pointwise handoff to `fast_pool`) schedule a
        // timed repaint via `retry_delay()`.
        if self.arm_submit_backoff() {
            (self.wakeup)();
        }
    }

    /// Return `true` while the short queue-full submit backoff window is active.
    pub(super) fn is_submit_backoff_active(&self) -> bool {
        lock_unpoisoned(&self.submit_backoff_until)
            .is_some_and(|deadline| Instant::now() < deadline)
    }

    /// Submit `job` to `pool`, guaranteeing that on rejection `on_reject` runs
    /// strictly **before** the rejected [`DecodeJob`] (and any RAII flight
    /// guard inside its closure) is dropped so `Drop` cannot trigger a 100% CPU
    /// repaint spin loop.
    ///
    /// Passes `is_full` (`true` for [`SubmitError::Full`], `false` for
    /// [`SubmitError::Closed`]) into `on_reject`. When `backoff_on_full` is
    /// `true` and `is_full` is `true`, arms the retry backoff deadline **before**
    /// `on_reject` (preventing a race where a UI thread woken by `on_reject`
    /// observes `is_submit_backoff_active() == false` and immediately respawns),
    /// then triggers a wakeup after `err` drops if transitioning from idle.
    pub(super) fn try_submit_guarded_with_reason(
        &self,
        pool: &DecodePoolHandle,
        job: DecodeJob,
        backoff_on_full: bool,
        on_reject: impl FnOnce(bool),
    ) -> bool {
        match pool.try_submit(job) {
            Ok(()) => true,
            Err(err) => {
                let is_full = matches!(err, SubmitError::Full(_));
                let should_wake = backoff_on_full && is_full && self.arm_submit_backoff();
                on_reject(is_full);
                drop(err);
                if should_wake {
                    (self.wakeup)();
                }
                false
            }
        }
    }

    /// Convenience wrapper around [`Self::try_submit_guarded_with_reason`] for
    /// callers that do not distinguish `Full` from `Closed`.
    pub(super) fn try_submit_guarded(
        &self,
        pool: &DecodePoolHandle,
        job: DecodeJob,
        backoff_on_full: bool,
        on_reject: impl FnOnce(),
    ) -> bool {
        self.try_submit_guarded_with_reason(pool, job, backoff_on_full, |_| on_reject())
    }

    /// Return `true` if a background overlay event requires re-running
    /// scheduling (e.g. queue eviction, transient/terminal failure, pass
    /// completion, or an elapsed queue-full backoff window).
    pub(super) fn take_reschedule_needed(&self) -> bool {
        let mut needed = self.reschedule_needed.swap(false, Ordering::AcqRel);
        let mut backoff = lock_unpoisoned(&self.submit_backoff_until);
        if let Some(deadline) = *backoff
            && Instant::now() >= deadline
        {
            *backoff = None;
            needed = true;
        }
        needed
    }

    /// Remaining backoff delay if a decode queue was recently full, or `None`
    /// when idle (preserving 0 idle re-renders).
    pub(super) fn retry_delay(&self) -> Option<Duration> {
        let deadline = (*lock_unpoisoned(&self.submit_backoff_until))?;
        Some(deadline.saturating_duration_since(Instant::now()))
    }

    /// Lock-free read of the monotonic scheduler flight revision counter
    /// (incremented under `self.scheduler` lock whenever `in_flight` or
    /// `active_passes` changes).
    pub(super) fn flight_rev(&self) -> u64 {
        self.flight_rev.load(Ordering::Acquire)
    }

    #[inline]
    fn bump_flight_rev(&self) {
        self.flight_rev.fetch_add(1, Ordering::Release);
    }

    /// Snapshot `(in_flight_count, pass_active)` for each active [`StreamKey`]
    /// together with the consistent `flight_rev` under a single scheduler lock
    /// acquisition.
    pub(super) fn layer_flight_stats_with_rev(
        &self,
        streams: impl IntoIterator<Item = StreamKey>,
    ) -> (Vec<(usize, bool)>, u64) {
        let sched = lock_unpoisoned(&self.scheduler);
        let stats = streams
            .into_iter()
            .map(|stream_key| {
                (
                    sched.in_flight_count_for_stream(stream_key),
                    sched.has_active_pass(stream_key),
                )
            })
            .collect();
        let rev = self.flight_rev.load(Ordering::Acquire);
        (stats, rev)
    }

    /// Return the subset of `streams` that currently have an in-flight
    /// pointwise tile fetch or active sequential pass.
    pub(super) fn filter_in_flight_streams(
        &self,
        streams: impl IntoIterator<Item = StreamKey>,
    ) -> HashSet<StreamKey> {
        let sched = lock_unpoisoned(&self.scheduler);
        streams
            .into_iter()
            .filter(|&sk| sched.in_flight_count_for_stream(sk) > 0 || sched.has_active_pass(sk))
            .collect()
    }

    /// Admit pointwise decode jobs for `rung` and report whether any candidate
    /// on this rung is still unfinished (neither cached in VRAM nor terminally
    /// failed).
    pub(super) fn admit_pointwise_rung(
        &self,
        meta: &PyramidMeta,
        rung: u8,
        candidates: &[TileKey],
        gpu_cache: &GpuTileCache,
        pending: &PendingUploads,
    ) -> (Vec<AdmittedTile>, bool) {
        let mut sched = lock_unpoisoned(&self.scheduler);
        let admitted = sched.admit_pointwise(
            meta,
            rung,
            candidates,
            |key| gpu_cache.contains(key) || pending.contains(key),
            &self.shutdown,
        );
        if !admitted.is_empty() {
            self.bump_flight_rev();
        }
        let unfinished = candidates
            .iter()
            .any(|k| !gpu_cache.contains(k) && !sched.is_pointwise_suppressed(k));
        (admitted, unfinished)
    }

    /// Update the active pass target for `meta.stream_key()`, admit a sequential
    /// pass for `rung` if needed, and cancel any superseded pass token strictly
    /// outside the scheduler lock.
    pub(super) fn admit_pass_rung(
        &self,
        meta: &PyramidMeta,
        rung: u8,
        from: u8,
        candidates: &[TileKey],
        gpu_cache: &GpuTileCache,
        pending: &PendingUploads,
    ) -> (Option<AdmittedPass>, bool) {
        let stream_key = meta.stream_key();
        let (cancelled_old, admitted, active) = {
            let mut sched = lock_unpoisoned(&self.scheduler);
            let cancelled_old = sched.update_target(stream_key, rung, Some(from));
            let admitted = sched.admit_pass(
                meta,
                rung,
                candidates,
                |key| gpu_cache.contains(key) || pending.contains(key),
                &self.shutdown,
            );
            if cancelled_old.is_some() || admitted.is_some() {
                self.bump_flight_rev();
            }
            let active = admitted.is_some() || sched.has_active_pass(stream_key);
            (cancelled_old, admitted, active)
        };
        if let Some(tok) = cancelled_old {
            tok.cancel();
        }
        (admitted, active)
    }

    pub(super) fn on_pointwise_arrived(&self, key: &TileKey, job_id: u64) -> bool {
        let mut sched = lock_unpoisoned(&self.scheduler);
        let arrived = sched.on_pointwise_arrived(key, job_id);
        if arrived {
            self.bump_flight_rev();
        }
        drop(sched);
        if arrived {
            self.hover_disk_tiles
                .note_arrived_level(key.source, key.stream_spec(), key.level);
        }
        arrived
    }

    pub(super) fn on_pointwise_failed(
        &self,
        key: &TileKey,
        job_id: u64,
        terminal: bool,
    ) -> Option<TileFailureOutcome> {
        let mut sched = lock_unpoisoned(&self.scheduler);
        let outcome = sched.on_pointwise_failed(key, job_id, terminal);
        if outcome.is_some() {
            self.bump_flight_rev();
        }
        outcome
    }

    pub(super) fn on_pointwise_offline(&self, key: &TileKey, job_id: u64) -> bool {
        let mut sched = lock_unpoisoned(&self.scheduler);
        let changed = if self.is_auto_streaming_halted() {
            sched.on_pointwise_offline(key, job_id)
        } else {
            // Linearize against rapid Online -> Offline/Paused -> Online toggles:
            // if auto-streaming is already active again (so
            // `clear_offline_deferred()` may have already run), drop in-flight
            // without poisoning `OfflineDeferred` so scheduling retries immediately.
            sched.cancel_in_flight(key, job_id)
        };
        if changed {
            self.bump_flight_rev();
        }
        changed
    }

    pub(super) fn cancel_pointwise_in_flight(&self, key: &TileKey, job_id: u64) -> bool {
        let mut sched = lock_unpoisoned(&self.scheduler);
        let cancelled = sched.cancel_in_flight(key, job_id);
        if cancelled {
            self.bump_flight_rev();
        }
        cancelled
    }

    pub(super) fn on_pass_tile_arrived(&self, stream_key: StreamKey, pass_id: u64, key: &TileKey) {
        let mut sched = lock_unpoisoned(&self.scheduler);
        let arrived = sched.on_pass_tile_arrived(stream_key, pass_id, key);
        if arrived {
            self.bump_flight_rev();
        }
        drop(sched);
        if arrived {
            self.hover_disk_tiles
                .note_arrived_level(key.source, key.stream_spec(), key.level);
        }
    }

    pub(super) fn finish_pass(&self, stream_key: StreamKey, pass_id: u64, succeeded: bool) -> bool {
        let mut sched = lock_unpoisoned(&self.scheduler);
        let finished = sched.finish_pass(stream_key, pass_id, succeeded);
        if finished {
            self.bump_flight_rev();
        }
        finished
    }

    pub(super) fn finish_pass_offline(&self, stream_key: StreamKey, pass_id: u64) -> bool {
        let cancelled_tok = {
            let mut sched = lock_unpoisoned(&self.scheduler);
            if self.is_auto_streaming_halted() {
                let finished = sched.finish_pass_offline(stream_key, pass_id);
                if finished {
                    self.bump_flight_rev();
                }
                return finished;
            }
            // Already resumed after a rapid Online -> Offline/Paused -> Online
            // toggle: abort without marking tiles `OfflineDeferred`.
            let aborted = sched.abort_pass(stream_key, pass_id);
            if aborted.is_some() {
                self.bump_flight_rev();
            }
            aborted
        };
        if let Some(tok) = cancelled_tok {
            tok.cancel();
            true
        } else {
            false
        }
    }

    pub(super) fn clear_offline_deferred(&self) -> bool {
        lock_unpoisoned(&self.scheduler).clear_offline_deferred()
    }

    /// Abort an active sequential pass in the scheduler and cancel its token
    /// strictly outside the scheduler lock. Returns `true` if the pass was
    /// still active when aborted.
    pub(super) fn abort_pass(&self, stream_key: StreamKey, pass_id: u64) -> bool {
        let token = {
            let mut sched = lock_unpoisoned(&self.scheduler);
            let token = sched.abort_pass(stream_key, pass_id);
            if token.is_some() {
                self.bump_flight_rev();
            }
            token
        };
        if let Some(tok) = token {
            tok.cancel();
            true
        } else {
            false
        }
    }

    /// Reconcile in-flight pointwise jobs across `streams` under a single
    /// scheduler lock acquisition, unioning duplicate [`StreamKey`]s before
    /// cancelling stale tokens strictly outside the lock.
    pub(super) fn reconcile_pointwise_streams<'a>(
        &self,
        streams: impl IntoIterator<Item = (StreamKey, &'a HashSet<TileKey>)>,
        gpu_cache: &GpuTileCache,
        pending: &PendingUploads,
    ) {
        use std::borrow::Cow;
        let mut merged: HashMap<StreamKey, Cow<'a, HashSet<TileKey>>> = HashMap::new();
        for (stream_key, wanted) in streams {
            match merged.entry(stream_key) {
                std::collections::hash_map::Entry::Vacant(e) => {
                    e.insert(Cow::Borrowed(wanted));
                }
                std::collections::hash_map::Entry::Occupied(mut e) => {
                    e.get_mut().to_mut().extend(wanted.iter().copied());
                }
            }
        }
        let mut to_cancel = Vec::new();
        {
            let mut sched = lock_unpoisoned(&self.scheduler);
            for (stream_key, wanted) in &merged {
                to_cancel.extend(
                    sched.reconcile_pointwise(*stream_key, wanted.as_ref(), |k| {
                        gpu_cache.contains(k) || pending.contains(k)
                    }),
                );
            }
            if !to_cancel.is_empty() {
                self.bump_flight_rev();
            }
        }
        for tok in to_cancel {
            tok.cancel();
        }
    }

    /// Cancel all pointwise and pass jobs for a single [`StreamKey`] under one
    /// scheduler lock acquisition, cancelling tokens strictly outside the lock.
    pub(super) fn cancel_stream(&self, stream_key: StreamKey) {
        let tokens = {
            let mut sched = lock_unpoisoned(&self.scheduler);
            let tokens = sched.reset_stream(stream_key);
            if !tokens.is_empty() {
                self.bump_flight_rev();
            }
            tokens
        };
        for tok in tokens {
            tok.cancel();
        }
    }

    /// Cancel any active pass and in-flight pointwise tiles for a specific
    /// `(stream_key, decode_rev)` revision, cancelling tokens strictly outside
    /// the scheduler lock.
    pub(super) fn cancel_stream_rev(&self, stream_key: StreamKey, decode_rev: u32) {
        let tokens = {
            let mut sched = lock_unpoisoned(&self.scheduler);
            let tokens = sched.cancel_stream_rev(stream_key, decode_rev);
            if !tokens.is_empty() {
                self.bump_flight_rev();
            }
            tokens
        };
        self.hover_disk_tiles
            .invalidate_stream_rev(stream_key, decode_rev);
        for tok in tokens {
            tok.cancel();
        }
    }

    /// Cancel all pointwise, pass, and deferred disk-write jobs for every source
    /// in `sources`, cancelling tokens strictly outside internal locks.
    pub(super) fn cancel_sources(&self, sources: impl IntoIterator<Item = SourceId>) {
        let sources: Vec<SourceId> = sources.into_iter().collect();
        let mut tokens = Vec::new();
        {
            let mut sched = lock_unpoisoned(&self.scheduler);
            for &source_id in &sources {
                tokens.extend(sched.reset_source(source_id));
            }
            if !tokens.is_empty() {
                self.bump_flight_rev();
            }
        }
        {
            let mut write_tokens = lock_unpoisoned(&self.source_write_tokens);
            for &source_id in &sources {
                if let Some((_, tok)) = write_tokens.remove(&source_id) {
                    tokens.push(tok);
                }
            }
        }
        if let Some(writer) = &self.tile_writer {
            for &source_id in &sources {
                writer.purge_source(source_id);
            }
        }
        for tok in tokens {
            tok.cancel();
        }
    }

    /// Cancel all pointwise and pass jobs for `source_id` (cancelling tokens
    /// strictly outside the scheduler lock) and invalidate decoded chunks.
    pub(super) fn purge_source_runtime(&self, source_id: SourceId) {
        self.cancel_sources([source_id]);
        self.chunk_cache.invalidate_source(source_id);
        self.hover_disk_tiles.invalidate_source(source_id);
    }

    #[cfg(test)]
    pub(super) fn active_in_flight_for_stream(&self, stream: StreamKey) -> usize {
        let sched = lock_unpoisoned(&self.scheduler);
        sched.in_flight_count_for_stream(stream)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use veldmap_core::budget::MemoryBudget;
    use veldmap_core::sync::{CancelToken, Wakeup};
    use veldmap_core::tile::{BandKey, PixelFormat, SourceId};
    use veldmap_net::{NetConfig, NetContext};
    use veldmap_raster::{
        DecodePool, DecodePoolConfig, LevelPlan, PyramidMeta, ServeMode, stream_spec_for_band,
    };

    use crate::gpu_tiles::{GpuTileCache, PendingUploads};

    use super::{OverlayRuntime, OverlayRuntimeDeps};

    #[test]
    fn late_offline_completion_after_returning_online_never_poisons_offline_deferred() {
        let budget = MemoryBudget::default();
        let shutdown = CancelToken::new();
        let pool_cfg = DecodePoolConfig {
            worker_count: 1,
            max_pending_jobs: 8,
            max_pending_bytes: 1024 * 1024,
        };
        let fast_pool = DecodePool::spawn_named("test-rt-fast", pool_cfg, shutdown.clone());
        let bulk_pool = DecodePool::spawn_named("test-rt-bulk", pool_cfg, shutdown.clone());
        let remote_pool = DecodePool::spawn_named("test-rt-remote", pool_cfg, shutdown.clone());
        let mut pending = PendingUploads::with_max_queued_bytes(budget.queued_upload_bytes);
        let done_tx = pending.sender().expect("upload sender");
        let wakeup: Wakeup = Arc::new(|| {});
        let net = Arc::new(NetContext::new(NetConfig::from_budget(&budget)).expect("net"));

        let runtime = OverlayRuntime::new(OverlayRuntimeDeps {
            budget,
            disk_cache: None,
            tile_writer: None,
            net: Some(Arc::clone(&net)),
            cog_header_cache: None,
            fast_pool: fast_pool.handle(),
            bulk_pool: bulk_pool.handle(),
            remote_pool: remote_pool.handle(),
            done_tx,
            wakeup,
            shutdown: shutdown.clone(),
        });

        let src = SourceId::from_stable_key("rapid-toggle-runtime-test");
        let spec = stream_spec_for_band(BandKey::Index(0), PixelFormat::R32Float);
        let pointwise_meta = PyramidMeta {
            source: src,
            spec,
            levels: vec![LevelPlan {
                serve: ServeMode::Pointwise,
                estimated_peak_bytes: 1024,
                fits: true,
            }],
        };
        let gpu_cache = GpuTileCache::new(1024 * 1024);
        let tile_key = pointwise_meta.tile_key(0, 0, 0);

        // 1. Admit pointwise tile while online.
        let (admitted, _) =
            runtime.admit_pointwise_rung(&pointwise_meta, 0, &[tile_key], &gpu_cache, &pending);
        assert_eq!(admitted.len(), 1);
        let job_id = admitted[0].job_id;

        // 2. Rapid Online -> Offline -> Online toggle where `clear_offline_deferred()`
        //    runs BEFORE the in-flight worker reports `on_pointwise_offline`.
        assert!(net.set_offline(true));
        assert!(net.set_offline(false));
        let _ = runtime.clear_offline_deferred();

        assert!(runtime.on_pointwise_offline(&tile_key, job_id));

        // Tile must NOT be stuck in `OfflineDeferred` — re-admission succeeds immediately!
        let (re_admitted, _) =
            runtime.admit_pointwise_rung(&pointwise_meta, 0, &[tile_key], &gpu_cache, &pending);
        assert_eq!(
            re_admitted.len(),
            1,
            "late on_pointwise_offline after returning online must not poison OfflineDeferred"
        );

        // 3. Same guarantee for sequential `Pass`: late `finish_pass_offline`
        //    while online must abort without marking tiles `OfflineDeferred`.
        let pass_src = SourceId::from_stable_key("rapid-toggle-pass-test");
        let pass_meta = PyramidMeta {
            source: pass_src,
            spec,
            levels: vec![LevelPlan {
                serve: ServeMode::Pass { from: 0 },
                estimated_peak_bytes: 1024,
                fits: true,
            }],
        };
        let pass_tile = pass_meta.tile_key(0, 0, 0);
        let (pass_admitted, _) =
            runtime.admit_pass_rung(&pass_meta, 0, 0, &[pass_tile], &gpu_cache, &pending);
        let pass = pass_admitted.expect("pass admitted");
        assert!(runtime.finish_pass_offline(pass.key, pass.pass_id));
        let (pass_re_admitted, _) =
            runtime.admit_pass_rung(&pass_meta, 0, 0, &[pass_tile], &gpu_cache, &pending);
        assert!(
            pass_re_admitted.is_some(),
            "late finish_pass_offline after returning online must not poison OfflineDeferred"
        );

        // 4. Pause / Metered while NetContext stays ONLINE: `on_pointwise_offline`
        //    and `finish_pass_offline` MUST still mark `OfflineDeferred` (gating on
        //    `is_auto_streaming_halted()`), preventing a 100% CPU re-admission spin
        //    loop while paused, then re-admit cleanly after unpausing.
        assert!(!runtime.is_offline());
        assert!(runtime.set_auto_stream_paused(true));
        assert!(runtime.is_auto_streaming_halted());
        assert!(
            runtime.online_net().is_ok(),
            "online_net() must remain strictly Offline-Mode-only while paused"
        );
        let pause_tile = pointwise_meta.tile_key(0, 1, 0);
        let (p_admitted, _) =
            runtime.admit_pointwise_rung(&pointwise_meta, 0, &[pause_tile], &gpu_cache, &pending);
        assert_eq!(p_admitted.len(), 1);
        assert!(runtime.on_pointwise_offline(&pause_tile, p_admitted[0].job_id));
        let (spin_check, _) =
            runtime.admit_pointwise_rung(&pointwise_meta, 0, &[pause_tile], &gpu_cache, &pending);
        assert!(
            spin_check.is_empty(),
            "paused pointwise tile must stay OfflineDeferred (zero re-admission spin loop)"
        );
        let pass_re = pass_re_admitted.expect("pass re-admitted");
        assert!(runtime.finish_pass_offline(pass_re.key, pass_re.pass_id));
        let (pass_spin_check, _) =
            runtime.admit_pass_rung(&pass_meta, 0, 0, &[pass_tile], &gpu_cache, &pending);
        assert!(
            pass_spin_check.is_none(),
            "paused sequential pass must stay OfflineDeferred (zero re-admission spin loop)"
        );

        assert!(runtime.set_auto_stream_paused(false));
        assert!(runtime.clear_offline_deferred());
        let (after_unpause, _) =
            runtime.admit_pointwise_rung(&pointwise_meta, 0, &[pause_tile], &gpu_cache, &pending);
        assert_eq!(
            after_unpause.len(),
            1,
            "unpausing + clear_offline_deferred must re-admit deferred tiles"
        );

        shutdown.cancel();
        pending.close();
        drop(runtime);
        remote_pool.shutdown();
        bulk_pool.shutdown();
        fast_pool.shutdown();
        let Ok(net) = Arc::try_unwrap(net) else {
            panic!("net should have no remaining references");
        };
        net.shutdown();
    }
}
