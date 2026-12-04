//! Unified batched SQLite tile persistence worker ([`TileWriteWorker`] /
//! [`TileWriteHandle`]) shared across pointwise raster overlays (offloaded
//! QOI / byte-shuffled LZ4 encoding off `fast_pool`) and live basemap /
//! Pass-2 XYZ tile streams (pre-encoded `EncodedImage` blobs).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use veldmap_core::sync::{CancelToken, lock_unpoisoned, wait_unpoisoned};
use veldmap_core::tile::{DecodedTile, PixelFormat, SourceId};
use veldmap_raster::{MAX_CACHED_TILE_DECODED_BYTES, encode_lz4_raw_tile, encode_qoi_rgba8};
use veldmap_storage::{DiskTileKey, TileBlobEncoding, TileDiskCache};

/// Maximum tiles buffered before committing a single SQLite batch write.
pub(crate) const TILE_WRITE_BATCH_MAX_TILES: usize = 16;

/// Maximum encoded bytes buffered before flushing a batch write (`4 MiB`).
pub(crate) const TILE_WRITE_BATCH_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Maximum pending tiles queued for [`TileWriteWorker`] before non-blocking
/// enqueue drops excess persistence writes (never stalling `fast_pool` or
/// Tokio fetcher tasks).
const TILE_WRITE_QUEUE_CAPACITY: usize = 256;

/// Maximum coalescing window waited by [`TileWriteWorker`] after receiving the
/// first tile of a batch before committing to SQLite (`50 ms`).
const TILE_WRITE_COALESCE_WINDOW: Duration = Duration::from_millis(50);

/// Format-dispatched lossless encoding for a mip-0 [`DecodedTile`] (`Qoi` for
/// `Rgba8UnormSrgb` display tiles; byte-shuffled `Lz4Raw` for `R32Float`,
/// `R8Uint`, and `R16Uint` scientific/categorical tiles).
pub(crate) fn encode_tile_blob(tile: &DecodedTile) -> Option<(TileBlobEncoding, Vec<u8>)> {
    let res = match tile.format() {
        PixelFormat::Rgba8UnormSrgb => encode_qoi_rgba8(
            tile.width(),
            tile.height(),
            tile.data(),
            MAX_CACHED_TILE_DECODED_BYTES,
        )
        .map(|bytes| (TileBlobEncoding::Qoi, bytes)),
        PixelFormat::R32Float | PixelFormat::R8Uint | PixelFormat::R16Uint => {
            encode_lz4_raw_tile(tile, MAX_CACHED_TILE_DECODED_BYTES)
                .map(|bytes| (TileBlobEncoding::Lz4Raw, bytes))
        }
    };
    match res {
        Ok(encoded) => Some(encoded),
        Err(err) => {
            tracing::warn!(
                format = ?tile.format(),
                width = tile.width(),
                height = tile.height(),
                error = %err,
                "Failed to encode overlay tile for disk cache"
            );
            None
        }
    }
}

/// Payload queued onto [`TileWriteWorker`]: either a raw mip-0 decoded overlay
/// tile requiring off-thread QOI/LZ4 compression or an already-encoded basemap
/// / Pass-2 XYZ image blob written verbatim.
pub(crate) enum TileWritePayload {
    /// Pointwise overlay mip-0 tile encoded on `veldmap-tile-write` off `fast_pool`.
    RawMip0(DecodedTile),
    /// Pre-encoded basemap / Pass-2 XYZ blob written directly without re-encoding.
    PreEncoded {
        encoding: TileBlobEncoding,
        bytes: Vec<u8>,
    },
}

struct PendingTileWrite {
    source_id: Option<SourceId>,
    disk_key: DiskTileKey,
    payload: TileWritePayload,
    write_gen: u64,
    source_cancel: CancelToken,
}

struct WriteQueueInner {
    items: VecDeque<PendingTileWrite>,
    closed: bool,
}

struct SharedWriteState {
    queue: Mutex<WriteQueueInner>,
    cvar: Condvar,
    next_write_gen: AtomicU64,
}

type SharedWriteQueue = Arc<SharedWriteState>;

/// Non-blocking producer handle feeding the shared [`TileWriteWorker`].
#[derive(Clone)]
pub(crate) struct TileWriteHandle {
    shared: SharedWriteQueue,
}

impl TileWriteHandle {
    /// Allocate a globally unique monotonic write generation for this worker so
    /// every `(write_gen, CancelToken)` group maintains an exact 1:1 mapping
    /// across both overlay sources and basemap/XYZ blob stores.
    pub(crate) fn alloc_write_gen(&self) -> u64 {
        self.shared.next_write_gen.fetch_add(1, Ordering::Relaxed)
    }

    fn enqueue(&self, item: PendingTileWrite) {
        if item.source_cancel.is_cancelled() {
            return;
        }
        let mut queue = lock_unpoisoned(&self.shared.queue);
        if queue.closed || queue.items.len() >= TILE_WRITE_QUEUE_CAPACITY {
            return;
        }
        queue.items.push_back(item);
        self.shared.cvar.notify_one();
    }

    /// Enqueue a pre-cloned mip-0 [`DecodedTile`] for off-thread QOI/LZ4
    /// encoding and batched SQLite persistence. Strictly non-blocking: drops
    /// the write if the bounded queue ([`TILE_WRITE_QUEUE_CAPACITY`], `256`
    /// tiles) is saturated, closed, or `source_cancel` fired.
    pub(crate) fn enqueue_mip0_tile(
        &self,
        source_id: SourceId,
        disk_key: DiskTileKey,
        mip0: DecodedTile,
        write_gen: u64,
        source_cancel: CancelToken,
    ) {
        self.enqueue(PendingTileWrite {
            source_id: Some(source_id),
            disk_key,
            payload: TileWritePayload::RawMip0(mip0),
            write_gen,
            source_cancel,
        });
    }

    /// Enqueue an already-encoded tile blob (e.g., basemap/XYZ
    /// [`TileBlobEncoding::EncodedImage`]) for batched SQLite persistence
    /// without re-encoding. Strictly non-blocking: drops the write if the
    /// bounded queue is saturated, closed, or `cancel` fired.
    ///
    /// Callers must pass a `write_gen` allocated via [`Self::alloc_write_gen`]
    /// paired 1:1 with `cancel` so grouped SQLite commits always enforce the
    /// matching cancellation token under SQLite's writer lock.
    pub(crate) fn enqueue_pre_encoded(
        &self,
        disk_key: DiskTileKey,
        encoding: TileBlobEncoding,
        bytes: Vec<u8>,
        write_gen: u64,
        cancel: CancelToken,
    ) {
        self.enqueue(PendingTileWrite {
            source_id: None,
            disk_key,
            payload: TileWritePayload::PreEncoded { encoding, bytes },
            write_gen,
            source_cancel: cancel,
        });
    }

    /// Immediately discard any queued but uncommitted overlay writes for
    /// `source_id` (paired with cancelling the source's write token before
    /// `clear_source` so pre-reload tiles can never race into SQLite).
    pub(crate) fn purge_source(&self, source_id: SourceId) {
        let mut queue = lock_unpoisoned(&self.shared.queue);
        queue.items.retain(|item| item.source_id != Some(source_id));
    }
}

/// Dedicated background worker (`"veldmap-tile-write"`) batching both
/// pointwise overlay QOI/LZ4 encoding and basemap/XYZ pre-encoded tile writes
/// into SQLite WAL transactions with zero idle wakeups and deterministic
/// shutdown joining.
pub(crate) struct TileWriteWorker {
    shared: SharedWriteQueue,
    handle: Option<JoinHandle<()>>,
}

impl TileWriteWorker {
    pub(crate) fn spawn(
        disk: Arc<TileDiskCache>,
        shutdown: CancelToken,
    ) -> (Self, TileWriteHandle) {
        let shared = Arc::new(SharedWriteState {
            queue: Mutex::new(WriteQueueInner {
                items: VecDeque::with_capacity(TILE_WRITE_BATCH_MAX_TILES),
                closed: false,
            }),
            cvar: Condvar::new(),
            next_write_gen: AtomicU64::new(1),
        });
        let worker_shared = Arc::clone(&shared);
        let builder = thread::Builder::new().name("veldmap-tile-write".to_owned());
        let handle = match builder.spawn(move || {
            run_tile_write_worker(worker_shared, disk, shutdown);
        }) {
            Ok(h) => Some(h),
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "Failed to spawn veldmap-tile-write worker; offloaded tile disk caching disabled"
                );
                lock_unpoisoned(&shared.queue).closed = true;
                None
            }
        };
        let producer = TileWriteHandle {
            shared: Arc::clone(&shared),
        };
        (Self { shared, handle }, producer)
    }

    /// Mark the queue closed and wake the worker thread so no new writes are
    /// accepted and an idle worker exits immediately.
    pub(crate) fn close(&self) {
        let mut queue = lock_unpoisoned(&self.shared.queue);
        queue.closed = true;
        self.shared.cvar.notify_all();
    }

    /// Close the queue and join the `"veldmap-tile-write"` thread.
    pub(crate) fn join(&mut self) {
        self.close();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for TileWriteWorker {
    fn drop(&mut self) {
        self.join();
    }
}

struct EncodedTileWrite {
    key: DiskTileKey,
    encoding: TileBlobEncoding,
    bytes: Vec<u8>,
    write_gen: u64,
    source_cancel: CancelToken,
}

fn drain_up_to<T>(queue: &mut VecDeque<T>, batch: &mut Vec<T>, max_len: usize) {
    while batch.len() < max_len {
        let Some(next) = queue.pop_front() else {
            break;
        };
        batch.push(next);
    }
}

fn run_tile_write_worker(
    shared: SharedWriteQueue,
    disk: Arc<TileDiskCache>,
    shutdown: CancelToken,
) {
    let mut batch: Vec<PendingTileWrite> = Vec::with_capacity(TILE_WRITE_BATCH_MAX_TILES);
    let mut encoded: Vec<EncodedTileWrite> = Vec::with_capacity(TILE_WRITE_BATCH_MAX_TILES);

    loop {
        batch.clear();
        {
            let mut queue = lock_unpoisoned(&shared.queue);
            while queue.items.is_empty() && !queue.closed && !shutdown.is_cancelled() {
                queue = wait_unpoisoned(&shared.cvar, queue);
            }
            if shutdown.is_cancelled() || (queue.closed && queue.items.is_empty()) {
                return;
            }
            if let Some(first) = queue.items.pop_front() {
                batch.push(first);
            }
            let deadline = Instant::now() + TILE_WRITE_COALESCE_WINDOW;
            while batch.len() < TILE_WRITE_BATCH_MAX_TILES && !shutdown.is_cancelled() {
                drain_up_to(&mut queue.items, &mut batch, TILE_WRITE_BATCH_MAX_TILES);
                if batch.len() >= TILE_WRITE_BATCH_MAX_TILES || queue.closed {
                    break;
                }
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                if rem.is_zero() {
                    break;
                }
                let (next_guard, wait_res) = match shared.cvar.wait_timeout(queue, rem) {
                    Ok(pair) => pair,
                    Err(poisoned) => poisoned.into_inner(),
                };
                queue = next_guard;
                if wait_res.timed_out() {
                    drain_up_to(&mut queue.items, &mut batch, TILE_WRITE_BATCH_MAX_TILES);
                    break;
                }
            }
        }

        if shutdown.is_cancelled() || disk.max_bytes() == 0 {
            continue;
        }

        encoded.clear();
        let mut encoded_bytes = 0usize;
        for item in batch.drain(..) {
            if shutdown.is_cancelled() || item.source_cancel.is_cancelled() {
                continue;
            }
            let prepared = match item.payload {
                TileWritePayload::RawMip0(tile) => encode_tile_blob(&tile),
                TileWritePayload::PreEncoded { encoding, bytes } => Some((encoding, bytes)),
            };
            if let Some((encoding, bytes)) = prepared {
                encoded_bytes = encoded_bytes.saturating_add(bytes.len());
                encoded.push(EncodedTileWrite {
                    key: item.disk_key,
                    encoding,
                    bytes,
                    write_gen: item.write_gen,
                    source_cancel: item.source_cancel,
                });
                if encoded_bytes >= TILE_WRITE_BATCH_MAX_BYTES {
                    flush_encoded_batch(&disk, &mut encoded, &shutdown);
                    encoded_bytes = 0;
                }
            }
        }
        flush_encoded_batch(&disk, &mut encoded, &shutdown);
    }
}

fn flush_encoded_batch(
    disk: &TileDiskCache,
    encoded: &mut Vec<EncodedTileWrite>,
    shutdown: &CancelToken,
) {
    if encoded.is_empty() || shutdown.is_cancelled() || disk.max_bytes() == 0 {
        encoded.clear();
        return;
    }
    // Group by monotonic `write_gen` using a stable sort so FIFO order for
    // duplicate `DiskTileKey` entries is preserved and each `(write_gen,
    // CancelToken)` group passes its exact cancellation token into
    // `put_encoded_batch_if_uncancelled` under SQLite's writer lock.
    encoded.sort_by_key(|entry| entry.write_gen);
    let mut start = 0usize;
    while start < encoded.len() {
        let write_gen = encoded[start].write_gen;
        let mut end = start + 1;
        while end < encoded.len() && encoded[end].write_gen == write_gen {
            end += 1;
        }
        let slice = &encoded[start..end];
        if let Some(first_active) = slice.iter().find(|e| !e.source_cancel.is_cancelled()) {
            let refs: Vec<(&DiskTileKey, TileBlobEncoding, &[u8])> = slice
                .iter()
                .filter(|entry| !entry.source_cancel.is_cancelled())
                .map(|entry| (&entry.key, entry.encoding, entry.bytes.as_slice()))
                .collect();
            if !refs.is_empty() {
                let _ = disk.put_encoded_batch_if_uncancelled(&refs, &first_active.source_cancel);
            }
        }
        start = end;
    }
    encoded.clear();
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use veldmap_core::sync::CancelToken;
    use veldmap_core::test_support::TestTempDir;
    use veldmap_core::tile::{DecodedTile, PixelFormat, SourceId, TileScheme};
    use veldmap_storage::{DiskTileKey, TileBlobEncoding, TileDiskCache};

    use super::TileWriteWorker;

    #[test]
    fn batched_worker_persists_raw_mip0_and_pre_encoded_while_source_purge_preserves_basemap() {
        let dir = TestTempDir::new("tile-writer-unified");
        let cache = Arc::new(
            TileDiskCache::open(dir.path().join("tiles.sqlite"), 16 * 1024 * 1024)
                .expect("open disk cache"),
        );
        let shutdown = CancelToken::new();
        let (mut worker, handle) = TileWriteWorker::spawn(Arc::clone(&cache), shutdown.clone());

        let source_a = SourceId::from_stable_key("overlay-source-a");
        let source_b = SourceId::from_stable_key("overlay-source-b");
        let cancel_a = shutdown.child_token();
        let cancel_b = shutdown.child_token();
        let cancel_basemap = shutdown.child_token();

        let key_a = DiskTileKey::new(
            "overlay-a",
            TileScheme::RasterPyramid { max_level: 1 },
            0,
            0,
            0,
        );
        let key_b = DiskTileKey::new(
            "overlay-b",
            TileScheme::RasterPyramid { max_level: 1 },
            0,
            1,
            0,
        );
        let key_base = DiskTileKey::new("basemap-xyz", TileScheme::WebMercator, 3, 2, 1);

        let rgba_tile =
            DecodedTile::try_new(4, 4, PixelFormat::Rgba8UnormSrgb, vec![200u8; 4 * 4 * 4])
                .expect("rgba tile");
        let float_tile = DecodedTile::try_new(4, 4, PixelFormat::R32Float, vec![0u8; 4 * 4 * 4])
            .expect("f32 tile");
        let jpeg_bytes = b"\xFF\xD8\xFF\xE0mock-basemap-blob".to_vec();

        // Enqueue source_b, immediately cancel + purge it before batch flush,
        // alongside source_a (RawMip0 -> Qoi) and basemap (PreEncoded -> EncodedImage).
        let gen_a = handle.alloc_write_gen();
        let gen_b = handle.alloc_write_gen();
        let gen_base = handle.alloc_write_gen();
        handle.enqueue_mip0_tile(source_b, key_b.clone(), float_tile, gen_b, cancel_b.clone());
        cancel_b.cancel();
        handle.purge_source(source_b);

        handle.enqueue_mip0_tile(source_a, key_a.clone(), rgba_tile, gen_a, cancel_a);
        handle.enqueue_pre_encoded(
            key_base.clone(),
            TileBlobEncoding::EncodedImage,
            jpeg_bytes.clone(),
            gen_base,
            cancel_basemap,
        );

        let deadline = Instant::now() + Duration::from_secs(3);
        let (got_a, got_base) = loop {
            let a = cache
                .get_encoded_entry(&key_a, Some(TileBlobEncoding::Qoi))
                .expect("read key_a");
            let base = cache
                .get_encoded_entry(&key_base, Some(TileBlobEncoding::EncodedImage))
                .expect("read key_base");
            if let (Some(a), Some(base)) = (a, base) {
                break (a, base);
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for unified TileWriteWorker batch commit"
            );
            std::thread::sleep(Duration::from_millis(10));
        };

        assert_eq!(got_a.1, TileBlobEncoding::Qoi);
        assert!(!got_a.2.is_empty());
        assert_eq!(got_base.1, TileBlobEncoding::EncodedImage);
        assert_eq!(got_base.2, jpeg_bytes);
        assert!(
            cache
                .get_encoded_entry(&key_b, Some(TileBlobEncoding::Lz4Raw))
                .expect("read key_b")
                .is_none(),
            "purged/cancelled overlay source write must never commit to SQLite"
        );

        shutdown.cancel();
        worker.join();
    }
}
