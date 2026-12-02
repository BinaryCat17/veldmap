//! Serialized off-UI-thread maintenance worker (`DiskCacheWorker`) handling
//! SQLite disk-cache stats, cap updates, full clears, and coalesced durable
//! `settings.json` / `session.json` / `sites.json` saves in FIFO order.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use veldmap_core::sync::{Wakeup, lock_unpoisoned};
use veldmap_storage::{
    CatalogDiskCache, CatalogDiskStats, DiskCacheStats, StorageError, StoragePaths, TileDiskCache,
};

use crate::worker::{CommandSendError, CommandWorker};

use super::session::AppSession;
use super::settings::AppSettings;
use super::sites::SavedSitesFile;

#[derive(Default)]
struct PersistenceFaultInner {
    settings: Option<String>,
    session: Option<String>,
    sites: Option<String>,
    schema_warnings: Vec<String>,
}

/// Lock-free fast-path tracker for `settings.json` / `session.json` / `sites.json`
/// persistence failures and newer-schema read-only warnings, kept separate from
/// [`DiskCacheStatus::notice`] so opening the Settings window never clears them.
#[derive(Default)]
pub(super) struct PersistenceFaults {
    has_fault: AtomicBool,
    inner: Mutex<PersistenceFaultInner>,
}

impl PersistenceFaults {
    fn has_any(inner: &PersistenceFaultInner) -> bool {
        inner.settings.is_some()
            || inner.session.is_some()
            || inner.sites.is_some()
            || !inner.schema_warnings.is_empty()
    }

    fn update_slot(
        &self,
        next: Option<String>,
        slot_of: impl FnOnce(&mut PersistenceFaultInner) -> &mut Option<String>,
    ) -> bool {
        let mut guard = lock_unpoisoned(&self.inner);
        let slot = slot_of(&mut guard);
        if *slot == next {
            return false;
        }
        *slot = next;
        let any = Self::has_any(&guard);
        self.has_fault.store(any, Ordering::Release);
        true
    }

    pub(super) fn add_schema_warning(&self, warning: String) {
        let mut guard = lock_unpoisoned(&self.inner);
        guard.schema_warnings.push(warning);
        self.has_fault.store(true, Ordering::Release);
    }

    pub(super) fn set_settings_result(&self, err: Option<String>) -> bool {
        self.update_slot(err, |inner| &mut inner.settings)
    }

    pub(super) fn set_session_result(&self, err: Option<String>) -> bool {
        self.update_slot(err, |inner| &mut inner.session)
    }

    pub(super) fn set_sites_result(&self, err: Option<String>) -> bool {
        self.update_slot(err, |inner| &mut inner.sites)
    }

    pub(super) fn summary(&self) -> Option<String> {
        if !self.has_fault.load(Ordering::Acquire) {
            return None;
        }
        let guard = lock_unpoisoned(&self.inner);
        let mut messages = Vec::new();
        for warn in &guard.schema_warnings {
            messages.push(warn.clone());
        }
        let mut save_parts = Vec::with_capacity(3);
        if let Some(s) = &guard.settings {
            save_parts.push(format!("settings ({s})"));
        }
        if let Some(sess) = &guard.session {
            save_parts.push(format!("session ({sess})"));
        }
        if let Some(sites) = &guard.sites {
            save_parts.push(format!("sites ({sites})"));
        }
        match save_parts.as_slice() {
            [] => {}
            [a] => messages.push(format!("Failed to save {a}")),
            [a, b] => messages.push(format!("Failed to save {a} and {b}")),
            [a, b, c] => messages.push(format!("Failed to save {a}, {b}, and {c}")),
            _ => unreachable!(),
        }
        if messages.is_empty() {
            None
        } else {
            Some(messages.join(" · "))
        }
    }

    pub(super) fn dismiss(&self) {
        if !self.has_fault.load(Ordering::Acquire) {
            return;
        }
        let mut guard = lock_unpoisoned(&self.inner);
        guard.settings = None;
        guard.session = None;
        guard.sites = None;
        guard.schema_warnings.clear();
        self.has_fault.store(false, Ordering::Release);
    }
}

/// Typed asynchronous maintenance outcome reported by [`DiskCacheWorker`]
/// (formatted into user-facing copy by the UI layer).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DiskCacheNotice {
    Cleared,
    ClearFailed(String),
    WorkerUnavailable,
    WorkerDisconnected,
}

/// Presentation-safe snapshot of `catalog.sqlite3` utilization.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CatalogCacheStatsView {
    pub(crate) page_count: u64,
    pub(crate) payload_bytes: u64,
    pub(crate) max_bytes: u64,
}

impl From<CatalogDiskStats> for CatalogCacheStatsView {
    fn from(s: CatalogDiskStats) -> Self {
        Self {
            page_count: s.page_count,
            payload_bytes: s.payload_bytes,
            max_bytes: s.max_bytes,
        }
    }
}

/// Snapshot of asynchronous disk cache stats and maintenance state.
#[derive(Clone, Debug, Default)]
pub(crate) struct DiskCacheStatus {
    pub(crate) available: bool,
    pub(crate) stats: Option<DiskCacheStats>,
    pub(crate) catalog_stats: Option<CatalogCacheStatsView>,
    pub(crate) busy: bool,
    pub(crate) notice: Option<DiskCacheNotice>,
}

enum CoalesceStep<T> {
    Update(T),
    Defer(DiskCacheCmd),
}

fn drain_coalesced<T>(
    rx: &mpsc::Receiver<DiskCacheCmd>,
    pending_cmd: &mut Option<DiskCacheCmd>,
    mut latest: T,
    mut classify: impl FnMut(DiskCacheCmd) -> CoalesceStep<T>,
) -> T {
    while let Ok(cmd) = rx.try_recv() {
        match classify(cmd) {
            CoalesceStep::Update(newer) => latest = newer,
            CoalesceStep::Defer(other) => {
                *pending_cmd = Some(other);
                break;
            }
        }
    }
    latest
}

enum DiskCacheCmd {
    RefreshStats,
    SetMaxBytes(u64),
    Clear,
    SaveSettings(Box<AppSettings>),
    SaveSession(Box<AppSession>),
    SaveSites(Box<SavedSitesFile>),
}

struct DiskWorkerCtx<'a> {
    cache: Option<&'a TileDiskCache>,
    catalog_cache: Option<&'a CatalogDiskCache>,
    paths: Option<&'a StoragePaths>,
    wakeup: &'a Wakeup,
    state: &'a Mutex<DiskCacheStatus>,
    clear_gen: &'a AtomicU64,
    persistence_faults: &'a PersistenceFaults,
}

impl DiskWorkerCtx<'_> {
    fn persist_json<T>(
        &self,
        label: &str,
        value: &T,
        save: impl FnOnce(&T, &StoragePaths) -> Result<(), StorageError>,
        record_result: impl FnOnce(&PersistenceFaults, Option<String>) -> bool,
    ) {
        let Some(paths) = self.paths else {
            return;
        };
        let changed = match save(value, paths) {
            Ok(()) => record_result(self.persistence_faults, None),
            Err(err) => {
                tracing::warn!(error = %err, "Failed to persist {label}");
                record_result(self.persistence_faults, Some(err.to_string()))
            }
        };
        if changed {
            (self.wakeup)();
        }
    }
}

fn handle_disk_cmd(
    cmd: DiskCacheCmd,
    rx: &mpsc::Receiver<DiskCacheCmd>,
    pending_cmd: &mut Option<DiskCacheCmd>,
    ctx: &DiskWorkerCtx<'_>,
) {
    match cmd {
        DiskCacheCmd::RefreshStats => {
            let tile_stats = ctx.cache.and_then(|c| c.stats().ok());
            let catalog_stats = ctx
                .catalog_cache
                .and_then(|c| c.stats().ok())
                .map(CatalogCacheStatsView::from);
            if tile_stats.is_some() || catalog_stats.is_some() {
                let mut st = lock_unpoisoned(ctx.state);
                if let Some(s) = tile_stats {
                    st.stats = Some(s);
                }
                if let Some(cs) = catalog_stats {
                    st.catalog_stats = Some(cs);
                }
                drop(st);
                (ctx.wakeup)();
            }
        }
        DiskCacheCmd::SetMaxBytes(max_bytes) => {
            if let Some(cache) = ctx.cache {
                if let Err(err) = cache.set_max_bytes(max_bytes) {
                    tracing::warn!(
                        error = %err,
                        "Failed to update SQLite disk cache budget"
                    );
                }
                if let Ok(stats) = cache.stats() {
                    lock_unpoisoned(ctx.state).stats = Some(stats);
                }
                (ctx.wakeup)();
            }
        }
        DiskCacheCmd::Clear => {
            if ctx.cache.is_none() && ctx.catalog_cache.is_none() {
                lock_unpoisoned(ctx.state).busy = false;
                return;
            }
            let mut errors = Vec::new();
            let mut any_cleared = false;
            let mut tile_stats = None;
            if let Some(cache) = ctx.cache {
                match cache.clear() {
                    Ok(()) => any_cleared = true,
                    Err(err) => errors.push(format!("tiles: {err}")),
                }
                tile_stats = cache.stats().ok();
            }
            let mut catalog_stats = None;
            if let Some(cat) = ctx.catalog_cache {
                match cat.clear() {
                    Ok(()) => any_cleared = true,
                    Err(err) => errors.push(format!("catalog: {err}")),
                }
                catalog_stats = cat.stats().ok().map(CatalogCacheStatsView::from);
            }
            let succeeded = errors.is_empty();
            {
                let mut st = lock_unpoisoned(ctx.state);
                st.busy = false;
                if let Some(s) = tile_stats {
                    st.stats = Some(s);
                }
                if let Some(cs) = catalog_stats {
                    st.catalog_stats = Some(cs);
                }
                if succeeded {
                    st.notice = Some(DiskCacheNotice::Cleared);
                } else {
                    st.notice = Some(DiskCacheNotice::ClearFailed(errors.join("; ")));
                }
            }
            if any_cleared {
                ctx.clear_gen.fetch_add(1, Ordering::Release);
            }
            (ctx.wakeup)();
        }
        DiskCacheCmd::SaveSettings(initial) => {
            let latest = drain_coalesced(rx, pending_cmd, initial, |cmd| match cmd {
                DiskCacheCmd::SaveSettings(newer) => CoalesceStep::Update(newer),
                other => CoalesceStep::Defer(other),
            });
            ctx.persist_json(
                "user settings",
                latest.as_ref(),
                AppSettings::save,
                PersistenceFaults::set_settings_result,
            );
        }
        DiskCacheCmd::SaveSession(initial) => {
            let latest = drain_coalesced(rx, pending_cmd, initial, |cmd| match cmd {
                DiskCacheCmd::SaveSession(newer) => CoalesceStep::Update(newer),
                other => CoalesceStep::Defer(other),
            });
            ctx.persist_json(
                "session",
                latest.as_ref(),
                AppSession::save,
                PersistenceFaults::set_session_result,
            );
        }
        DiskCacheCmd::SaveSites(initial) => {
            let latest = drain_coalesced(rx, pending_cmd, initial, |cmd| match cmd {
                DiskCacheCmd::SaveSites(newer) => CoalesceStep::Update(newer),
                other => CoalesceStep::Defer(other),
            });
            ctx.persist_json(
                "saved sites",
                latest.as_ref(),
                SavedSitesFile::save,
                PersistenceFaults::set_sites_result,
            );
        }
    }
}

/// Serialized off-UI-thread worker handling SQLite stats, cap changes, full
/// clears, and coalesced durable `settings.json` / `session.json` / `sites.json`
/// writes in FIFO order (never blocking the egui frame loop and draining cleanly
/// before joining on shutdown).
pub(super) struct DiskCacheWorker {
    worker: CommandWorker<DiskCacheCmd>,
    state: Arc<Mutex<DiskCacheStatus>>,
    clear_gen: Arc<AtomicU64>,
}

impl DiskCacheWorker {
    pub(super) fn spawn(
        cache: Option<Arc<TileDiskCache>>,
        catalog_cache: Option<Arc<CatalogDiskCache>>,
        paths: Option<StoragePaths>,
        wakeup: Wakeup,
        persistence_faults: Arc<PersistenceFaults>,
    ) -> Option<Self> {
        if cache.is_none() && catalog_cache.is_none() && paths.is_none() {
            return None;
        }
        let state = Arc::new(Mutex::new(DiskCacheStatus {
            available: cache.is_some() || catalog_cache.is_some(),
            stats: None,
            catalog_stats: None,
            busy: false,
            notice: None,
        }));
        let clear_gen = Arc::new(AtomicU64::new(0));
        let worker_state = Arc::clone(&state);
        let worker_clear_gen = Arc::clone(&clear_gen);

        let worker = CommandWorker::try_spawn("veldmap-disk-cache-ui", move |rx| {
            let ctx = DiskWorkerCtx {
                cache: cache.as_deref(),
                catalog_cache: catalog_cache.as_deref(),
                paths: paths.as_ref(),
                wakeup: &wakeup,
                state: &worker_state,
                clear_gen: &worker_clear_gen,
                persistence_faults: &persistence_faults,
            };
            let mut pending_cmd: Option<DiskCacheCmd> = None;
            while let Some(cmd) = pending_cmd.take().or_else(|| rx.recv().ok()) {
                handle_disk_cmd(cmd, &rx, &mut pending_cmd, &ctx);
            }
        })?;

        Some(Self {
            worker,
            state,
            clear_gen,
        })
    }

    pub(super) fn snapshot(&self) -> DiskCacheStatus {
        lock_unpoisoned(&self.state).clone()
    }

    pub(super) fn clear_gen(&self) -> u64 {
        self.clear_gen.load(Ordering::Acquire)
    }

    pub(super) fn clear_notice(&self) {
        lock_unpoisoned(&self.state).notice = None;
    }

    pub(super) fn request_refresh(&self) {
        let _ = self.worker.send(DiskCacheCmd::RefreshStats);
    }

    pub(super) fn request_set_max_bytes(&self, max_bytes: u64) {
        let _ = self.worker.send(DiskCacheCmd::SetMaxBytes(max_bytes));
    }

    pub(super) fn request_save_settings(&self, settings: AppSettings) -> bool {
        self.worker
            .send(DiskCacheCmd::SaveSettings(Box::new(settings)))
            .is_ok()
    }

    pub(super) fn request_save_session(&self, session: AppSession) -> bool {
        self.worker
            .send(DiskCacheCmd::SaveSession(Box::new(session)))
            .is_ok()
    }

    pub(super) fn request_save_sites(&self, sites: SavedSitesFile) -> bool {
        self.worker
            .send(DiskCacheCmd::SaveSites(Box::new(sites)))
            .is_ok()
    }

    pub(super) fn request_clear(&self) {
        {
            let mut st = lock_unpoisoned(&self.state);
            if !st.available || st.busy {
                return;
            }
            st.busy = true;
            st.notice = None;
        }
        if let Err(err) = self.worker.send(DiskCacheCmd::Clear) {
            let mut st = lock_unpoisoned(&self.state);
            st.busy = false;
            st.notice = Some(match err {
                CommandSendError::Closed => DiskCacheNotice::WorkerUnavailable,
                CommandSendError::Disconnected => DiskCacheNotice::WorkerDisconnected,
            });
        }
    }

    pub(super) fn close_channel(&mut self) {
        self.worker.close_channel();
    }

    pub(super) fn join(&mut self) {
        self.worker.join();
    }
}
