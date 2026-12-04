//! Shared `#[cfg(test)]` harness ([`OverlayTestHarness`]) owning an
//! [`OverlayManager`], [`TwoLaneDecodePool`], [`PendingUploads`], optional
//! [`NetContext`], optional [`TileDiskCache`], wakeup counter, and RAII
//! [`TestTempDir`] with deterministic teardown on [`Drop`].

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use veldmap_core::budget::MemoryBudget;
use veldmap_core::sync::{CancelToken, Wakeup};
use veldmap_core::test_support::TestTempDir;
use veldmap_net::{NetConfig, NetContext};
use veldmap_raster::{TwoLaneDecodePool, TwoLaneDecodePoolConfig};
use veldmap_storage::TileDiskCache;

use crate::gpu_tiles::PendingUploads;
use crate::layers::{
    LayerId, OpenOverlayRequest, OverlayIoEvent, OverlayManager, OverlayManagerDeps,
};
use crate::tile_writer::TileWriteWorker;

/// Configuration options for [`OverlayTestHarness::new`].
#[derive(Clone, Debug, Default)]
pub(crate) struct OverlayTestConfig {
    pub(crate) budget: MemoryBudget,
    pub(crate) with_net: bool,
    pub(crate) disk_cache_bytes: Option<u64>,
}

/// Self-contained RAII test harness for `OverlayManager`-backed unit tests
/// across `layers`, `analytics`, and `export`.
pub(crate) struct OverlayTestHarness {
    pub(crate) overlays: OverlayManager,
    pub(crate) pending: PendingUploads,
    pub(crate) budget: MemoryBudget,
    pub(crate) disk_cache: Option<Arc<TileDiskCache>>,
    pub(crate) net: Option<Arc<NetContext>>,
    pub(crate) wakeups: Arc<AtomicUsize>,
    pub(crate) shutdown: CancelToken,
    decode_pool: Option<TwoLaneDecodePool>,
    tile_writer: Option<TileWriteWorker>,
    tmp_dir: TestTempDir,
}

impl OverlayTestHarness {
    /// Construct a new test harness with the given `tag` and [`OverlayTestConfig`].
    pub(crate) fn new(tag: &str, config: OverlayTestConfig) -> Self {
        let tmp_dir = TestTempDir::new(tag);
        let budget = config.budget;
        let disk_cache = config.disk_cache_bytes.map(|cap_bytes| {
            Arc::new(
                TileDiskCache::open(tmp_dir.path().join("tiles.sqlite"), cap_bytes)
                    .expect("open test tile disk cache"),
            )
        });
        let net = config.with_net.then(|| {
            Arc::new(NetContext::new(NetConfig::from_budget(&budget)).expect("init NetContext"))
        });
        let shutdown = CancelToken::new();
        let decode_pool = TwoLaneDecodePool::spawn(
            TwoLaneDecodePoolConfig::from_budget(&budget),
            shutdown.clone(),
        );
        let pending = PendingUploads::with_max_queued_bytes(budget.queued_upload_bytes);
        let done_tx = pending.sender().expect("upload sender");
        let wakeups = Arc::new(AtomicUsize::new(0));
        let wake_counter = Arc::clone(&wakeups);
        let wakeup: Wakeup = Arc::new(move || {
            wake_counter.fetch_add(1, Ordering::Relaxed);
        });
        let (tile_writer, tile_write_handle) = match &disk_cache {
            Some(disk) => {
                let (worker, handle) = TileWriteWorker::spawn(Arc::clone(disk), shutdown.clone());
                (Some(worker), Some(handle))
            }
            None => (None, None),
        };
        let overlays = OverlayManager::new(OverlayManagerDeps {
            budget,
            disk_cache: disk_cache.clone(),
            tile_writer: tile_write_handle,
            net: net.clone(),
            cog_header_cache: None,
            fast_pool: decode_pool.fast_handle(),
            bulk_pool: decode_pool.bulk_handle(),
            done_tx,
            wakeup,
            shutdown: shutdown.clone(),
        });
        Self {
            overlays,
            pending,
            budget,
            disk_cache,
            net,
            wakeups,
            shutdown,
            decode_pool: Some(decode_pool),
            tile_writer,
            tmp_dir,
        }
    }

    /// Construct an offline harness (`net = None`, `disk_cache = None`).
    pub(crate) fn offline(tag: &str) -> Self {
        Self::new(tag, OverlayTestConfig::default())
    }

    /// Construct an online harness (`net = Some(...)`, `disk_cache = None`).
    pub(crate) fn with_net(tag: &str) -> Self {
        Self::new(
            tag,
            OverlayTestConfig {
                with_net: true,
                ..OverlayTestConfig::default()
            },
        )
    }

    /// Construct a harness with a `TileDiskCache` of `disk_cache_bytes` and
    /// optional `NetContext`.
    pub(crate) fn with_disk_cache(tag: &str, with_net: bool, disk_cache_bytes: u64) -> Self {
        Self::new(
            tag,
            OverlayTestConfig {
                with_net,
                disk_cache_bytes: Some(disk_cache_bytes),
                ..OverlayTestConfig::default()
            },
        )
    }

    /// Construct an online harness with a custom `remote_prefetch_bytes` budget.
    pub(crate) fn with_remote_prefetch(tag: &str, remote_prefetch_bytes: usize) -> Self {
        Self::new(
            tag,
            OverlayTestConfig {
                budget: MemoryBudget {
                    remote_prefetch_bytes,
                    ..MemoryBudget::default()
                },
                with_net: true,
                disk_cache_bytes: None,
            },
        )
    }

    /// Join a relative file path inside this harness's temporary directory.
    pub(crate) fn path(&self, name: &str) -> PathBuf {
        self.tmp_dir.path().join(name)
    }

    /// Borrow the active [`TileDiskCache`] (panics if constructed without `disk_cache_bytes`).
    pub(crate) fn disk_cache(&self) -> &Arc<TileDiskCache> {
        self.disk_cache
            .as_ref()
            .expect("OverlayTestHarness constructed without TileDiskCache")
    }

    /// Current wakeup invocation count.
    pub(crate) fn wakeup_count(&self) -> usize {
        self.wakeups.load(Ordering::Relaxed)
    }

    /// Open a local raster file synchronously and return its [`LayerId`].
    pub(crate) fn open_local_sync(&mut self, path: &Path) -> LayerId {
        self.overlays
            .begin_open_file(OpenOverlayRequest {
                path,
                fly_to: false,
                visible: true,
                opacity: 1.0,
                crs_override: None,
                style: None,
                local_lens: None,
                restore_id: None,
            })
            .expect("queue local open");
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let (events, _) = self.overlays.poll_io_events();
            for ev in events {
                if let OverlayIoEvent::Opened { id, .. } = ev {
                    return id;
                }
                if let OverlayIoEvent::Failed { error, .. } = ev {
                    panic!("open_local_sync failed: {error}");
                }
            }
            assert!(
                Instant::now() < deadline,
                "timed out opening {}",
                path.display()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for OverlayTestHarness {
    fn drop(&mut self) {
        self.overlays.begin_shutdown();
        self.shutdown.cancel();
        if let Some(net) = &self.net {
            net.signal_shutdown();
        }
        if let Some(writer) = &self.tile_writer {
            writer.close();
        }
        self.pending.close();
        if let Some(pool) = self.decode_pool.take() {
            pool.shutdown();
        }
        self.overlays.finish_shutdown();
        if let Some(net) = &self.net {
            net.shutdown();
        }
        if let Some(mut writer) = self.tile_writer.take() {
            writer.join();
        }
    }
}
