//! Adapters bridging `veldmap-storage` and `veldmap-raster` into `veldmap-net`'s
//! storage- and codec-agnostic traits (`TileBlobStore` and `TileDecodeExecutor`).

use std::sync::{Arc, OnceLock};

use veldmap_core::sync::{CancelToken, Wakeup};
use veldmap_core::tile::QuadTileId;
use veldmap_net::{
    BlobLease, BlobStoreError, DecodeFailure, DecodeRequest, TileBlobStore, TileDecodeExecutor,
};
use veldmap_raster::{
    DecodeJob, DecodeJobKey, DecodePoolHandle, decode_map_tile_premultiplied_with_mipmaps,
    decode_map_tile_with_mipmaps,
};
use veldmap_storage::{DiskTileEntry, DiskTileKey, StorageError, TileBlobEncoding, TileDiskCache};

use crate::gpu_tiles::UploadSender;
use crate::tile_writer::TileWriteHandle;

use super::polar_rim::PolarRimTracker;

/// Adapter bridging `veldmap-storage`'s [`TileDiskCache`] (and optional shared
/// batched [`TileWriteHandle`]) into `veldmap-net`'s storage-agnostic
/// [`TileBlobStore`] trait using ABA-safe [`DiskTileEntry`] leases and
/// cancellation-checked writes.
pub(super) struct SqliteBlobStore {
    cache: Arc<TileDiskCache>,
    writer: Option<TileWriteHandle>,
    write_gen: u64,
    /// First [`CancelToken`] bound 1:1 to `write_gen` (typically
    /// `LiveTilePipeline`'s shutdown token). Any call passing a distinct
    /// [`CancelToken`] allocates a dedicated `write_gen` so two distinct
    /// tokens can never collide in `TileWriteWorker`'s grouped SQLite commits.
    bound_cancel: OnceLock<CancelToken>,
}

impl SqliteBlobStore {
    pub(super) fn new(cache: Arc<TileDiskCache>, writer: Option<TileWriteHandle>) -> Self {
        let write_gen = writer.as_ref().map_or(0, TileWriteHandle::alloc_write_gen);
        Self {
            cache,
            writer,
            write_gen,
            bound_cancel: OnceLock::new(),
        }
    }

    fn disk_key(source_key: &str, id: QuadTileId) -> DiskTileKey {
        DiskTileKey::new(
            source_key,
            id.scheme.into_tile_scheme(),
            id.level,
            id.x,
            id.y,
        )
    }

    fn map_err(err: StorageError) -> BlobStoreError {
        BlobStoreError::Backend(err.to_string())
    }
}

impl TileBlobStore for SqliteBlobStore {
    fn get(
        &self,
        source_key: &str,
        id: QuadTileId,
    ) -> Result<Option<(Vec<u8>, BlobLease)>, BlobStoreError> {
        let key = Self::disk_key(source_key, id);
        let Some((entry, _, payload)) = self
            .cache
            .get_encoded_entry(&key, Some(TileBlobEncoding::EncodedImage))
            .map_err(Self::map_err)?
        else {
            return Ok(None);
        };
        Ok(Some((payload, BlobLease::new(entry))))
    }

    fn touch(&self, lease: BlobLease) {
        if let Some(entry) = lease.downcast::<DiskTileEntry>() {
            self.cache.touch_entry(entry);
        }
    }

    fn put(
        &self,
        source_key: &str,
        id: QuadTileId,
        payload: &[u8],
        cancel: &CancelToken,
    ) -> Result<(), BlobStoreError> {
        let key = Self::disk_key(source_key, id);
        if let Some(writer) = &self.writer {
            if self.cache.max_bytes() > 0 && !cancel.is_cancelled() {
                let primary = self.bound_cancel.get_or_init(|| cancel.clone());
                let write_gen = if primary.same_token(cancel) {
                    self.write_gen
                } else {
                    writer.alloc_write_gen()
                };
                writer.enqueue_pre_encoded(
                    key,
                    TileBlobEncoding::EncodedImage,
                    payload.to_vec(),
                    write_gen,
                    cancel.clone(),
                );
            }
            Ok(())
        } else {
            self.cache
                .put_encoded_if_uncancelled(&key, TileBlobEncoding::EncodedImage, payload, cancel)
                .map_err(Self::map_err)
        }
    }

    fn delete(&self, lease: BlobLease) -> Result<(), BlobStoreError> {
        let Some(entry) = lease.downcast::<DiskTileEntry>() else {
            return Ok(());
        };
        self.cache
            .delete_entry(entry)
            .map(|_| ())
            .map_err(Self::map_err)
    }

    fn put_is_non_blocking(&self) -> bool {
        self.writer.is_some()
    }
}

/// Adapter bridging `veldmap-raster`'s generic [`DecodePoolHandle`] into
/// `veldmap-net`'s codec-agnostic [`TileDecodeExecutor`] trait.
pub(super) struct RasterDecodeExecutor {
    pub(super) pool: DecodePoolHandle,
    pub(super) done_tx: UploadSender,
    pub(super) wakeup: Wakeup,
    pub(super) shutdown: CancelToken,
    pub(super) polar_rim: Arc<PolarRimTracker>,
}

impl TileDecodeExecutor for RasterDecodeExecutor {
    fn submit(&self, req: DecodeRequest) -> bool {
        let key = req.key;
        let premultiplied_alpha = req.premultiplied_alpha;
        let queued_bytes = req.bytes.len();
        let cancel = req.cancel.clone();
        let done_tx = self.done_tx.clone();
        let wakeup = Arc::clone(&self.wakeup);
        let shutdown = self.shutdown.clone();
        let polar_rim = Arc::clone(&self.polar_rim);
        let bytes = req.bytes;
        let on_decoded = req.on_decoded;

        self.pool.submit(DecodeJob {
            key: DecodeJobKey::Tile(key),
            priority: req.priority,
            queued_bytes,
            cancel: req.cancel,
            work: Box::new(move || {
                let decoded = if premultiplied_alpha {
                    decode_map_tile_premultiplied_with_mipmaps(&bytes)
                } else {
                    decode_map_tile_with_mipmaps(&bytes)
                };
                match decoded {
                    Ok(tile) => {
                        if shutdown.is_cancelled() || cancel.is_cancelled() {
                            on_decoded.complete(Err(DecodeFailure::Aborted));
                            return;
                        }
                        // Skip polar-rim ingestion for Pass-2 transparent XYZ
                        // overlays (only Pass-1 opaque basemaps synthesize
                        // harmonic polar caps).
                        if !premultiplied_alpha && let Some(quad_id) = key.quad_id() {
                            polar_rim.ingest_live_tile(key.source, quad_id, &tile);
                        }
                        match done_tx.send_if_uncancelled((key, tile), &cancel) {
                            Ok(true) => {
                                on_decoded.complete(Ok(()));
                                (wakeup)();
                            }
                            Ok(false) | Err(_) => {
                                on_decoded.complete(Err(DecodeFailure::Aborted));
                            }
                        }
                    }
                    Err(err) => {
                        tracing::debug!(
                            ?key,
                            error = %err,
                            "Failed to decode map tile payload"
                        );
                        on_decoded.complete(Err(DecodeFailure::InvalidPayload(err.to_string())));
                    }
                }
            }),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use veldmap_core::sync::CancelToken;
    use veldmap_core::test_support::TestTempDir;
    use veldmap_core::tile::{PlanetaryScheme, QuadTileId};
    use veldmap_net::TileBlobStore;
    use veldmap_storage::TileDiskCache;

    use crate::tile_writer::TileWriteWorker;

    use super::SqliteBlobStore;

    #[test]
    fn sqlite_blob_store_with_tile_writer_flushes_pre_encoded_tiles_in_fifo_order() {
        let dir = TestTempDir::new("sqlite-blob-store-writer");
        let cache = Arc::new(
            TileDiskCache::open(dir.path().join("tiles.sqlite"), 16 * 1024 * 1024)
                .expect("open disk cache"),
        );
        let shutdown = CancelToken::new();
        let (mut worker, handle) = TileWriteWorker::spawn(Arc::clone(&cache), shutdown.clone());
        let blocking_store = SqliteBlobStore::new(Arc::clone(&cache), None);
        assert!(!blocking_store.put_is_non_blocking());
        let store = SqliteBlobStore::new(Arc::clone(&cache), Some(handle));
        assert!(store.put_is_non_blocking());

        let tile_a = QuadTileId {
            scheme: PlanetaryScheme::WebMercator,
            level: 4,
            x: 7,
            y: 5,
        };
        let tile_b = QuadTileId {
            scheme: PlanetaryScheme::WebMercator,
            level: 4,
            x: 8,
            y: 5,
        };
        let blob_a_v1 = b"\x89PNG-v1-stale";
        let blob_a_v2 = b"\x89PNG-v2-latest";
        let blob_b = b"\xFF\xD8\xFF\xE0jpeg-tile-b";

        store
            .put("osm-test", tile_a, blob_a_v1, &shutdown)
            .expect("enqueue tile_a v1");
        store
            .put("osm-test", tile_a, blob_a_v2, &shutdown)
            .expect("enqueue tile_a v2");
        store
            .put("osm-test", tile_b, blob_b, &shutdown)
            .expect("enqueue tile_b");

        let deadline = Instant::now() + Duration::from_secs(3);
        let (got_a, got_b) = loop {
            let a = store.get("osm-test", tile_a).expect("get tile_a");
            let b = store.get("osm-test", tile_b).expect("get tile_b");
            if let (Some((a_bytes, _)), Some((b_bytes, _))) = (a, b) {
                break (a_bytes, b_bytes);
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for SqliteBlobStore TileWriteWorker flush"
            );
            std::thread::sleep(Duration::from_millis(10));
        };

        assert_eq!(
            got_a, blob_a_v2,
            "stable sort must preserve FIFO overwrite order for duplicate keys"
        );
        assert_eq!(got_b, blob_b);

        // Distinct CancelTokens must never collide under one write_gen:
        // cancelling `tok_cancelled` immediately after enqueueing alongside an
        // active `shutdown` write must keep the active write intact while
        // preventing the cancelled write from piggybacking on `shutdown`'s gen.
        let tile_c_active = QuadTileId {
            scheme: PlanetaryScheme::WebMercator,
            level: 4,
            x: 9,
            y: 5,
        };
        let tile_d_cancelled = QuadTileId {
            scheme: PlanetaryScheme::WebMercator,
            level: 4,
            x: 10,
            y: 5,
        };
        let tok_cancelled = CancelToken::new();
        store
            .put("osm-test", tile_c_active, b"\x89PNG-active-c", &shutdown)
            .expect("enqueue active c");
        store
            .put(
                "osm-test",
                tile_d_cancelled,
                b"\x89PNG-cancelled-d",
                &tok_cancelled,
            )
            .expect("enqueue cancelled d");
        tok_cancelled.cancel();

        let deadline2 = Instant::now() + Duration::from_secs(3);
        loop {
            if store
                .get("osm-test", tile_c_active)
                .expect("get tile_c_active")
                .is_some()
            {
                break;
            }
            assert!(
                Instant::now() < deadline2,
                "timed out waiting for active tile_c flush"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            store
                .get("osm-test", tile_d_cancelled)
                .expect("get tile_d_cancelled")
                .is_none(),
            "cancelled distinct CancelToken must not commit under primary write_gen"
        );

        shutdown.cancel();
        worker.join();
    }
}
