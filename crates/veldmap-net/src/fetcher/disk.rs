//! Bounded async disk-cache lookup, corrupt-entry deletion, and best-effort
//! write persistence for [`crate::LiveTilePipeline`].

use std::sync::Arc;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use veldmap_core::sync::CancelToken;
use veldmap_core::tile::{QuadTileId, TileKey};

use crate::basemap::LiveBasemapSpec;
use crate::{BlobLease, BlobStoreError, TileBlobStore};

/// Maximum concurrent blocking disk-cache write/delete tasks (`cache.put()` /
/// `cache.delete()`) so burst completions serialize cleanly without piling up
/// contending Tokio blocking threads on a single-writer backend.
const MAX_CONCURRENT_DISK_WRITES: usize = 1;

/// Maximum total pending + active post-decode disk-cache write/delete tasks so
/// slow blocking disk writes never accumulate unbounded queued tasks while
/// absorbing bursts from concurrent HTTP tile fetches.
const MAX_QUEUED_DISK_WRITES: usize = 128;

/// Maximum concurrent best-effort LRU recency touch tasks so burst disk-cache
/// hits never pile up unbounded `spawn_blocking` tasks.
const MAX_CONCURRENT_DISK_TOUCHES: usize = 8;

/// Outcome of a bounded blocking disk-cache read.
pub(super) enum DiskReadOutcome {
    Hit(Vec<u8>, BlobLease),
    Miss,
    Cancelled,
    Error(String),
}

/// Encapsulates the optional [`TileBlobStore`] together with its bounded
/// write/delete and touch backpressure semaphores so non-disk pipelines
/// allocate zero gate semaphores and permits always stay held until the
/// blocking call completes.
#[derive(Clone)]
pub(super) struct DiskCacheGate {
    store: Arc<dyn TileBlobStore>,
    put_queue_sem: Arc<Semaphore>,
    put_sem: Arc<Semaphore>,
    touch_permits: Arc<Semaphore>,
}

impl DiskCacheGate {
    pub(super) fn new(store: Arc<dyn TileBlobStore>) -> Self {
        Self {
            store,
            put_queue_sem: Arc::new(Semaphore::new(MAX_QUEUED_DISK_WRITES)),
            put_sem: Arc::new(Semaphore::new(MAX_CONCURRENT_DISK_WRITES)),
            touch_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_DISK_TOUCHES)),
        }
    }

    /// Perform a cancellable blocking lookup for `(spec.cache_key(), id)`.
    ///
    /// Moves `disk_slot` into `spawn_blocking` so cancelling mid-read never
    /// releases the disk-lookup concurrency slot while the blocking SQLite
    /// `store.get()` call is still executing.
    pub(super) async fn get(
        &self,
        spec: &Arc<LiveBasemapSpec>,
        id: QuadTileId,
        cancel: &CancelToken,
        disk_slot: impl Send + 'static,
    ) -> DiskReadOutcome {
        if cancel.is_cancelled() {
            return DiskReadOutcome::Cancelled;
        }
        let store = Arc::clone(&self.store);
        let spec = Arc::clone(spec);
        let cancel_for_get = cancel.clone();
        let res = tokio::select! {
            _ = cancel.cancelled() => return DiskReadOutcome::Cancelled,
            res = tokio::task::spawn_blocking(move || {
                let _disk_slot = disk_slot;
                if cancel_for_get.is_cancelled() {
                    return DiskReadOutcome::Cancelled;
                }
                match store.get(spec.cache_key(), id) {
                    Ok(Some((bytes, lease))) => DiskReadOutcome::Hit(bytes, lease),
                    Ok(None) => DiskReadOutcome::Miss,
                    Err(BlobStoreError::Backend(msg)) => DiskReadOutcome::Error(msg),
                }
            }) => res,
        };
        if cancel.is_cancelled() {
            return DiskReadOutcome::Cancelled;
        }
        match res {
            Ok(outcome) => outcome,
            Err(join_err) => DiskReadOutcome::Error(format!("blocking task failed: {join_err}")),
        }
    }

    async fn run_bounded_write(
        store: Arc<dyn TileBlobStore>,
        put_sem: Arc<Semaphore>,
        queue_permit: OwnedSemaphorePermit,
        cancel: CancelToken,
        key: TileKey,
        op_label: &'static str,
        op: impl FnOnce(&dyn TileBlobStore, &CancelToken) -> Result<(), BlobStoreError> + Send + 'static,
    ) {
        let put_permit = tokio::select! {
            _ = cancel.cancelled() => return,
            res = put_sem.acquire_owned() => match res {
                Ok(p) => p,
                Err(_) => return,
            },
        };
        let cancel_for_write = cancel.clone();
        let res = tokio::select! {
            _ = cancel.cancelled() => return,
            res = tokio::task::spawn_blocking(move || {
                let _queue_permit = queue_permit;
                let _put_permit = put_permit;
                if cancel_for_write.is_cancelled() {
                    return Ok(());
                }
                op(store.as_ref(), &cancel_for_write)
            }) => res,
        };
        match res {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                tracing::debug!(?key, error = %err, op = op_label, "Disk cache write failed");
            }
            Err(join_err) => {
                tracing::debug!(
                    ?key,
                    error = %join_err,
                    op = op_label,
                    "Disk cache write blocking task failed"
                );
            }
        }
    }

    /// Record an LRU recency touch for a decode-validated [`BlobLease`] on the
    /// blocking thread pool so opportunistic touch flushes never stall Tokio
    /// async worker threads, dropping excess best-effort touches under burst
    /// cache-hit saturation.
    pub(super) fn touch_async(&self, lease: BlobLease, shutdown: &CancelToken) {
        if shutdown.is_cancelled() {
            return;
        }
        let Ok(permit) = Arc::clone(&self.touch_permits).try_acquire_owned() else {
            return;
        };
        let store = Arc::clone(&self.store);
        let shutdown = shutdown.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            if !shutdown.is_cancelled() {
                store.touch(lease);
            }
        });
    }

    /// Best-effort bounded deletion of a corrupt cached tile entry represented
    /// by `lease`.
    ///
    /// Both `queue_permit` and `put_permit` are moved into `spawn_blocking` so
    /// cancellation mid-delete never drops `queue_permit` early while the
    /// blocking SQLite call is still executing.
    pub(super) async fn delete_corrupt(
        &self,
        lease: BlobLease,
        key: TileKey,
        cancel: &CancelToken,
    ) {
        if cancel.is_cancelled() {
            return;
        }
        let Ok(queue_permit) = Arc::clone(&self.put_queue_sem).try_acquire_owned() else {
            tracing::debug!(
                ?key,
                "Skipping corrupt disk tile deletion under write-queue backpressure"
            );
            return;
        };
        Self::run_bounded_write(
            Arc::clone(&self.store),
            Arc::clone(&self.put_sem),
            queue_permit,
            cancel.clone(),
            key,
            "delete_corrupt",
            move |store, _| store.delete(lease),
        )
        .await;
    }

    /// Persist decode-validated bytes to disk.
    ///
    /// When the injected [`TileBlobStore`] is already non-blocking (e.g.
    /// backed by a dedicated batched background writer), invokes `store.put`
    /// inline with zero `tokio::spawn` / `spawn_blocking` / 1-permit overhead;
    /// otherwise spawns a bounded best-effort blocking write.
    pub(super) fn persist_async(
        &self,
        spec: Arc<LiveBasemapSpec>,
        key: TileKey,
        id: QuadTileId,
        bytes: Arc<[u8]>,
        shutdown: CancelToken,
    ) {
        if shutdown.is_cancelled() {
            return;
        }
        if self.store.put_is_non_blocking() {
            if let Err(err) = self.store.put(spec.cache_key(), id, &bytes, &shutdown) {
                tracing::debug!(
                    ?key,
                    error = %err,
                    op = "persist_tile",
                    "Disk cache write failed"
                );
            }
            return;
        }
        let Ok(queue_permit) = Arc::clone(&self.put_queue_sem).try_acquire_owned() else {
            tracing::debug!(
                ?key,
                "Skipping best-effort tile disk write under write-queue backpressure"
            );
            return;
        };
        let store = Arc::clone(&self.store);
        let put_sem = Arc::clone(&self.put_sem);
        tokio::spawn(Self::run_bounded_write(
            store,
            put_sem,
            queue_permit,
            shutdown,
            key,
            "persist_tile",
            move |store, cancel| store.put(spec.cache_key(), id, &bytes, cancel),
        ));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use veldmap_core::tile::PlanetaryScheme;

    use super::*;

    struct NonBlockingCounterStore {
        puts: AtomicUsize,
    }

    impl TileBlobStore for NonBlockingCounterStore {
        fn get(
            &self,
            _source_key: &str,
            _id: QuadTileId,
        ) -> Result<Option<(Vec<u8>, BlobLease)>, BlobStoreError> {
            Ok(None)
        }

        fn touch(&self, _lease: BlobLease) {}

        fn put(
            &self,
            _source_key: &str,
            _id: QuadTileId,
            _payload: &[u8],
            _cancel: &CancelToken,
        ) -> Result<(), BlobStoreError> {
            self.puts.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }

        fn delete(&self, _lease: BlobLease) -> Result<(), BlobStoreError> {
            Ok(())
        }

        fn put_is_non_blocking(&self) -> bool {
            true
        }
    }

    #[test]
    fn non_blocking_store_persists_burst_inline_without_semaphore_drops() {
        let store = Arc::new(NonBlockingCounterStore {
            puts: AtomicUsize::new(0),
        });
        let gate = DiskCacheGate::new(Arc::clone(&store) as Arc<dyn TileBlobStore>);
        let spec = Arc::new(LiveBasemapSpec::eox_sentinel2_cloudless());
        let shutdown = CancelToken::new();
        let bytes: Arc<[u8]> = Arc::from([1u8, 2, 3, 4]);

        // Runs synchronously outside any Tokio runtime, proving zero
        // `tokio::spawn` / `spawn_blocking` / 32-permit drop bottleneck.
        for x in 0..80u32 {
            let id = QuadTileId {
                scheme: PlanetaryScheme::WebMercator,
                level: 8,
                x,
                y: 0,
            };
            gate.persist_async(
                Arc::clone(&spec),
                spec.tile_key(id),
                id,
                Arc::clone(&bytes),
                shutdown.clone(),
            );
        }

        assert_eq!(store.puts.load(Ordering::Acquire), 80);
    }
}
