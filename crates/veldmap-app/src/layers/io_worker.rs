//! Non-blocking local raster fingerprinting, GeoTIFF/PNG/JPEG opening, and
//! reload disk-cache invalidation routed onto `TwoLaneDecodePool::bulk()`
//! (eliminating a dedicated permanent overlay I/O OS thread while keeping the
//! fast interactive decode lane unblocked).

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};

use veldmap_core::geo::Frame;
use veldmap_core::sync::{CancelToken, lock_unpoisoned};
use veldmap_raster::{DecodeJob, DecodeJobKey, RasterSource, SubmitError};

use super::opener::{OpenRasterError, open_local_raster};
use super::runtime::OverlayRuntime;
use super::{CrsOverride, LayerId, LayerInitOptions};

/// Starting job-ID namespace for local overlay open/reload jobs submitted onto
/// `TwoLaneDecodePool::bulk()` (disjoint from `RemoteOpenTracker` `1..` and
/// `OverlayRuntime::alloc_refresh_open_id` `(1 << 63)..`).
const LOCAL_OPEN_JOB_ID_START: u64 = 1 << 62;

/// Parameters describing a non-blocking reload of an existing overlay layer.
pub(super) struct ReloadRequest {
    pub(super) id: LayerId,
    pub(super) reload_seq: u64,
    pub(super) crs_override_epoch: u64,
    pub(super) path: PathBuf,
    pub(super) old_fingerprint_hex: String,
    pub(super) clear_old_disk_cache: bool,
    pub(super) crs_override: Option<CrsOverride>,
    pub(super) cancel: CancelToken,
}

/// Completed outcome of a background overlay open.
pub(super) struct OpenedPayload {
    pub(super) epoch: u64,
    pub(super) path: PathBuf,
    pub(super) fly_to: bool,
    pub(super) options: LayerInitOptions,
    pub(super) restore_id: Option<u64>,
    pub(super) outcome: Result<(Arc<dyn RasterSource>, Frame), OpenRasterError>,
}

/// Completed outcome of a background overlay reload.
pub(super) struct ReloadedPayload {
    pub(super) id: LayerId,
    pub(super) reload_seq: u64,
    pub(super) crs_override_epoch: u64,
    pub(super) path: PathBuf,
    pub(super) outcome: Result<(Arc<dyn RasterSource>, Frame), OpenRasterError>,
}

/// Commands processed off the UI thread on `TwoLaneDecodePool::bulk()`.
pub(super) enum OverlayIoCmd {
    Open {
        epoch: u64,
        cancel: CancelToken,
        path: PathBuf,
        fly_to: bool,
        options: LayerInitOptions,
        restore_id: Option<u64>,
    },
    Reload(ReloadRequest),
}

impl OverlayIoCmd {
    fn cancel_token(&self) -> CancelToken {
        match self {
            Self::Open { cancel, .. } => cancel.clone(),
            Self::Reload(req) => req.cancel.clone(),
        }
    }
}

/// Results posted back from background local open/reload jobs to `OverlayManager`.
pub(super) enum OverlayIoResult {
    Opened(Box<OpenedPayload>),
    Reloaded(Box<ReloadedPayload>),
}

fn handle_io_cmd(cmd: OverlayIoCmd, runtime: &OverlayRuntime, res_tx: &Sender<OverlayIoResult>) {
    if runtime.shutdown.is_cancelled() {
        return;
    }
    match cmd {
        OverlayIoCmd::Open {
            epoch,
            cancel,
            path,
            fly_to,
            options,
            restore_id,
        } => {
            if cancel.is_cancelled() {
                return;
            }
            let outcome = open_local_raster(
                &path,
                &runtime.fingerprint_cache,
                &runtime.budget,
                false,
                options.crs_override.as_ref(),
                &cancel,
            );
            if cancel.is_cancelled() {
                return;
            }
            let _ = res_tx.send(OverlayIoResult::Opened(Box::new(OpenedPayload {
                epoch,
                path,
                fly_to,
                options,
                restore_id,
                outcome,
            })));
            (runtime.wakeup)();
        }
        OverlayIoCmd::Reload(ReloadRequest {
            id,
            reload_seq,
            crs_override_epoch,
            path,
            old_fingerprint_hex,
            clear_old_disk_cache,
            crs_override,
            cancel,
        }) => {
            if cancel.is_cancelled() {
                return;
            }
            runtime.fingerprint_cache.invalidate(&path);
            let outcome = open_local_raster(
                &path,
                &runtime.fingerprint_cache,
                &runtime.budget,
                true,
                crs_override.as_ref(),
                &cancel,
            );
            if cancel.is_cancelled() {
                return;
            }
            // Clear disk cache entries inline AFTER reopen succeeds and BEFORE
            // posting `Reloaded` so a failed reload preserves existing state
            // and newly scheduled tile reads never race stale SQLite rows.
            if let Ok((ref source, _)) = outcome
                && !cancel.is_cancelled()
                && let Some(ref disk) = runtime.disk_cache
            {
                let new_fp = source.fingerprint().to_hex();
                if clear_old_disk_cache || new_fp == old_fingerprint_hex {
                    let _ = disk.clear_source(&old_fingerprint_hex);
                }
                if new_fp != old_fingerprint_hex {
                    let _ = disk.clear_source(&new_fp);
                }
            }
            if cancel.is_cancelled() {
                return;
            }
            let _ = res_tx.send(OverlayIoResult::Reloaded(Box::new(ReloadedPayload {
                id,
                reload_seq,
                crs_override_epoch,
                path,
                outcome,
            })));
            (runtime.wakeup)();
        }
    }
}

/// Queue dispatching local raster open/reload jobs onto
/// `TwoLaneDecodePool::bulk()` with overflow buffering if the bounded bulk
/// queue is momentarily full during burst restores.
pub(super) struct LocalOverlayIoQueue {
    runtime: Arc<OverlayRuntime>,
    res_tx: Sender<OverlayIoResult>,
    res_rx: Receiver<OverlayIoResult>,
    overflow: Mutex<VecDeque<DecodeJob>>,
    /// Serializes local open/reload execution across `bulk_pool` workers so
    /// concurrent reloads or open+reload bursts on the same path preserve
    /// FIFO cache-invalidation ordering without requiring a dedicated OS thread.
    io_serialize: Arc<Mutex<()>>,
    next_job_id: AtomicU64,
}

impl LocalOverlayIoQueue {
    pub(super) fn new(runtime: Arc<OverlayRuntime>) -> Self {
        let (res_tx, res_rx) = mpsc::channel();
        Self {
            runtime,
            res_tx,
            res_rx,
            overflow: Mutex::new(VecDeque::new()),
            io_serialize: Arc::new(Mutex::new(())),
            next_job_id: AtomicU64::new(LOCAL_OPEN_JOB_ID_START),
        }
    }

    fn build_job(&self, cmd: OverlayIoCmd) -> Option<DecodeJob> {
        let cancel = cmd.cancel_token();
        if cancel.is_cancelled() {
            return None;
        }
        let job_id = self.next_job_id.fetch_add(1, Ordering::Relaxed);
        let rt = Arc::clone(&self.runtime);
        let tx = self.res_tx.clone();
        let serialize = Arc::clone(&self.io_serialize);
        Some(DecodeJob {
            key: DecodeJobKey::Open(job_id),
            priority: veldmap_core::tile::TilePriority::default(),
            queued_bytes: 0,
            cancel,
            work: Box::new(move || {
                let _guard = lock_unpoisoned(&serialize);
                handle_io_cmd(cmd, &rt, &tx);
            }),
        })
    }

    /// Submit a local open/reload command onto `bulk_pool`, buffering into the
    /// local overflow queue if `bulk_pool` is momentarily full. Returns `false`
    /// only when the decode pool has shut down.
    pub(super) fn send(&self, cmd: OverlayIoCmd) -> bool {
        if self.runtime.shutdown.is_cancelled() {
            return false;
        }
        self.pump_overflow();
        let Some(job) = self.build_job(cmd) else {
            return true;
        };
        if !lock_unpoisoned(&self.overflow).is_empty() {
            lock_unpoisoned(&self.overflow).push_back(job);
            self.runtime.note_submit_backoff();
            return true;
        }
        match self.runtime.bulk_pool.try_submit(job) {
            Ok(()) | Err(SubmitError::Cancelled(_) | SubmitError::Duplicate(_)) => true,
            Err(SubmitError::Full(rejected)) => {
                lock_unpoisoned(&self.overflow).push_back(rejected);
                self.runtime.note_submit_backoff();
                true
            }
            Err(SubmitError::Closed(_)) => false,
        }
    }

    fn pump_overflow(&self) {
        loop {
            let next = {
                let mut q = lock_unpoisoned(&self.overflow);
                if self.runtime.shutdown.is_cancelled() {
                    q.clear();
                    return;
                }
                q.pop_front()
            };
            let Some(job) = next else {
                return;
            };
            match self.runtime.bulk_pool.try_submit(job) {
                Ok(()) | Err(SubmitError::Cancelled(_) | SubmitError::Duplicate(_)) => {}
                Err(SubmitError::Full(rejected)) => {
                    lock_unpoisoned(&self.overflow).push_front(rejected);
                    self.runtime.note_submit_backoff();
                    return;
                }
                Err(SubmitError::Closed(_)) => {
                    lock_unpoisoned(&self.overflow).clear();
                    return;
                }
            }
        }
    }

    pub(super) fn try_recv(&self) -> Option<OverlayIoResult> {
        self.pump_overflow();
        self.res_rx.try_recv().ok()
    }

    pub(super) fn clear_overflow(&self) {
        lock_unpoisoned(&self.overflow).clear();
    }
}
