//! Pure host-RAM-scaled per-cache memory budgets (`MemoryBudget`) and
//! thread-safe active decode memory reservation (`DecodeBudgetTracker`).
//!
//! Avoids lock-reentrant cross-cache shrinking by assigning independent fixed
//! startup caps to each cache and decoding lane.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};

use thiserror::Error;

use crate::sync::{CancelToken, lock_unpoisoned};
use crate::tile::PixelFormat;

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;

/// Fallback assumed host physical RAM (`8 GiB`) when OS RAM inspection is
/// unavailable.
pub const DEFAULT_FALLBACK_HOST_RAM_BYTES: u64 = 8 * GIB;

/// Fixed startup host-RAM-scaled memory caps across VeldMap's CPU and GPU
/// caches and decode lanes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryBudget {
    /// Configured physical host RAM in bytes (clamped to `[1 GiB, 256 GiB]`).
    pub host_ram_bytes: u64,
    /// Concurrent active decode working-memory ceiling in bytes.
    pub decode_working_bytes: u64,
    /// Bounded LRU decoded-chunk cache byte cap for pointwise raster reads.
    pub decoded_chunk_cache_bytes: usize,
    /// Per-tile source region ceiling in bytes (half of the chunk cache so
    /// pointwise reads stay bounded across all pixel formats).
    pub region_cap_bytes: u64,
    /// Fast/pointwise decode lane pending-queue byte cap.
    pub fast_lane_pending_bytes: usize,
    /// Bulk/pass/full-image decode lane pending-queue byte cap.
    pub bulk_lane_pending_bytes: usize,
    /// Baseline GPU tile VRAM cache cap (scaled up to 2 GiB on larger hosts).
    pub gpu_tile_cache_bytes: usize,
    /// CPU-side queued decoded-tile byte cap awaiting GPU upload.
    pub queued_upload_bytes: usize,
    /// Host-RAM-scaled byte cap for the shared 64 KiB HTTP Range LRU block pool.
    pub range_block_pool_bytes: usize,
    /// Upfront memory-permit ceiling for pinned coalesced remote COG prefetch batches.
    pub remote_prefetch_bytes: usize,
    /// Upper bound on cached remote TIFF/BigTIFF IFD & offset-table bytes on open.
    pub remote_ifd_limit_bytes: u64,
}

impl MemoryBudget {
    /// Compute deterministic per-cache caps scaled from `host_ram_bytes`.
    pub fn for_host_ram(host_ram_bytes: u64) -> Self {
        let ram = host_ram_bytes.clamp(GIB, 256 * GIB);
        let decode_working_bytes = (ram / 8).clamp(256 * MIB, 2 * GIB);
        let decoded_chunk_cache_bytes = (decode_working_bytes / 4).clamp(64 * MIB, 512 * MIB);
        let region_cap_bytes = decoded_chunk_cache_bytes / 2;
        let lane_pending = (ram / 128).clamp(32 * MIB, 128 * MIB) as usize;
        let gpu_tile_cache_bytes = (ram / 8).clamp(512 * MIB, 2 * GIB) as usize;
        let queued_upload_bytes = (ram / 128).clamp(64 * MIB, 128 * MIB) as usize;
        let range_block_pool_bytes = (ram / 64).clamp(32 * MIB, 256 * MIB) as usize;
        let remote_prefetch_bytes = (ram / 128).clamp(16 * MIB, 128 * MIB) as usize;
        let remote_ifd_limit_bytes = (decode_working_bytes / 16).clamp(4 * MIB, 64 * MIB);

        Self {
            host_ram_bytes: ram,
            decode_working_bytes,
            decoded_chunk_cache_bytes: decoded_chunk_cache_bytes as usize,
            region_cap_bytes,
            fast_lane_pending_bytes: lane_pending,
            bulk_lane_pending_bytes: lane_pending,
            gpu_tile_cache_bytes,
            queued_upload_bytes,
            range_block_pool_bytes,
            remote_prefetch_bytes,
            remote_ifd_limit_bytes,
        }
    }

    /// Derive the per-tile source region pixel ceiling for a concrete
    /// [`PixelFormat`] from [`Self::region_cap_bytes`].
    pub const fn region_cap_pixels_for(&self, format: PixelFormat) -> u64 {
        self.region_cap_bytes / (format.bytes_per_pixel() as u64)
    }
}

impl Default for MemoryBudget {
    /// Deterministic default budget assuming [`DEFAULT_FALLBACK_HOST_RAM_BYTES`].
    fn default() -> Self {
        Self::for_host_ram(DEFAULT_FALLBACK_HOST_RAM_BYTES)
    }
}

/// Errors returned when admitting or reserving decode working memory.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum BudgetError {
    #[error("decode working set {requested} B exceeds memory budget {cap} B ({detail})")]
    ExceedsCap {
        requested: u64,
        cap: u64,
        detail: String,
    },
    #[error("memory budget reservation cancelled")]
    Cancelled,
}

/// Opaque FIFO queue ticket issued by [`FifoByteLedger::enqueue_waiter`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WaitTicket(u64);

/// Runtime-agnostic FIFO ticketed byte-reservation ledger enforcing
/// `active_bytes <= cap_bytes` without starving large waiters behind smaller
/// concurrent requests.
///
/// Sync ([`DecodeBudgetTracker`]) and async (`PrefetchBudget` in `veldmap-net`)
/// trackers wrap this ledger in their own `Mutex` + wakeup primitive (`Condvar`
/// or `tokio::sync::Notify`) so fairness and wake-up rules stay identical.
pub struct FifoByteLedger {
    cap_bytes: u64,
    active_bytes: u64,
    #[cfg(any(test, feature = "test-support"))]
    peak_bytes: u64,
    next_ticket: u64,
    waiters: VecDeque<WaitTicket>,
}

impl FifoByteLedger {
    /// Create a new ledger capped at `cap_bytes`.
    pub const fn new(cap_bytes: u64) -> Self {
        Self {
            cap_bytes,
            active_bytes: 0,
            #[cfg(any(test, feature = "test-support"))]
            peak_bytes: 0,
            next_ticket: 0,
            waiters: VecDeque::new(),
        }
    }

    /// Configured capacity ceiling in bytes.
    pub const fn cap_bytes(&self) -> u64 {
        self.cap_bytes
    }

    /// Currently reserved active bytes.
    #[cfg(any(test, feature = "test-support"))]
    pub const fn active_bytes(&self) -> u64 {
        self.active_bytes
    }

    /// High-water mark of `active_bytes` observed over the ledger's lifetime.
    #[cfg(any(test, feature = "test-support"))]
    pub const fn peak_bytes(&self) -> u64 {
        self.peak_bytes
    }

    #[cfg(test)]
    pub(crate) fn has_waiters(&self) -> bool {
        !self.waiters.is_empty()
    }

    fn record_grant(&mut self, bytes: u64) {
        self.active_bytes += bytes;
        #[cfg(any(test, feature = "test-support"))]
        {
            self.peak_bytes = self.peak_bytes.max(self.active_bytes);
        }
    }

    /// Attempt to reserve `bytes` immediately when no waiters are queued ahead
    /// and sufficient headroom is available.
    pub fn try_acquire_now(&mut self, bytes: u64) -> bool {
        if !self.waiters.is_empty() || bytes > self.cap_bytes.saturating_sub(self.active_bytes) {
            return false;
        }
        self.record_grant(bytes);
        true
    }

    /// Enqueue a FIFO waiter ticket at the tail of the queue.
    pub fn enqueue_waiter(&mut self) -> WaitTicket {
        let ticket = WaitTicket(self.next_ticket);
        self.next_ticket = self.next_ticket.wrapping_add(1);
        self.waiters.push_back(ticket);
        ticket
    }

    /// Attempt to claim `bytes` for `ticket` when it is at the queue head and
    /// fits within remaining capacity. Returns `Some(should_wake_next)` on
    /// grant, or `None` while still waiting.
    pub fn try_acquire_ticket(&mut self, ticket: WaitTicket, bytes: u64) -> Option<bool> {
        if self.waiters.front() == Some(&ticket)
            && bytes <= self.cap_bytes.saturating_sub(self.active_bytes)
        {
            self.waiters.pop_front();
            self.record_grant(bytes);
            Some(!self.waiters.is_empty())
        } else {
            None
        }
    }

    /// Remove a cancelled/dropped waiter `ticket`. Returns `true` when the
    /// removed ticket was the queue head and additional waiters remain (meaning
    /// the caller should wake waiting tasks outside the lock).
    pub fn cancel_waiter(&mut self, ticket: WaitTicket) -> bool {
        let removed_head = if let Some(pos) = self.waiters.iter().position(|&t| t == ticket) {
            self.waiters.remove(pos);
            pos == 0
        } else {
            false
        };
        removed_head && !self.waiters.is_empty()
    }

    /// Release `bytes` previously reserved from this ledger. Returns `true`
    /// when waiters are queued and should be woken outside the lock.
    pub fn release(&mut self, bytes: u64) -> bool {
        self.active_bytes = self.active_bytes.saturating_sub(bytes);
        !self.waiters.is_empty()
    }
}

struct WaiterGuard<'a> {
    inner: &'a TrackerInner,
    ticket: Option<WaitTicket>,
}

impl Drop for WaiterGuard<'_> {
    fn drop(&mut self) {
        let Some(ticket) = self.ticket.take() else {
            return;
        };
        let wake = lock_unpoisoned(&self.inner.state).cancel_waiter(ticket);
        if wake {
            self.inner.cvar.notify_all();
        }
    }
}

struct TrackerInner {
    cap_bytes: u64,
    state: Mutex<FifoByteLedger>,
    cvar: Condvar,
}

/// Thread-safe active decode working-memory tracker enforcing
/// `active_bytes <= cap_bytes` across concurrent decode workers.
#[derive(Clone)]
pub struct DecodeBudgetTracker {
    inner: Arc<TrackerInner>,
}

impl DecodeBudgetTracker {
    /// Create a new tracker capped at `cap_bytes`.
    pub fn new(cap_bytes: u64) -> Self {
        Self {
            inner: Arc::new(TrackerInner {
                cap_bytes,
                state: Mutex::new(FifoByteLedger::new(cap_bytes)),
                cvar: Condvar::new(),
            }),
        }
    }

    /// Currently reserved active working bytes.
    #[cfg(any(test, feature = "test-support"))]
    pub fn active_bytes(&self) -> u64 {
        lock_unpoisoned(&self.inner.state).active_bytes()
    }

    /// High-water mark of `active_bytes` observed over the tracker's lifetime.
    #[cfg(any(test, feature = "test-support"))]
    pub fn peak_bytes(&self) -> u64 {
        lock_unpoisoned(&self.inner.state).peak_bytes()
    }

    fn check_cap(&self, bytes: u64) -> Result<(), BudgetError> {
        if bytes > self.inner.cap_bytes {
            return Err(BudgetError::ExceedsCap {
                requested: bytes,
                cap: self.inner.cap_bytes,
                detail: "single decode reservation exceeds total decode cap".to_string(),
            });
        }
        Ok(())
    }

    fn make_lease(&self, bytes: u64) -> BudgetLease {
        BudgetLease {
            inner: Arc::clone(&self.inner),
            bytes,
        }
    }

    fn try_reserve_unchecked(&self, bytes: u64) -> Option<BudgetLease> {
        let granted = lock_unpoisoned(&self.inner.state).try_acquire_now(bytes);
        granted.then(|| self.make_lease(bytes))
    }

    /// Attempt to reserve `bytes` immediately without blocking.
    ///
    /// Returns `Err(BudgetError::ExceedsCap)` when `bytes` exceeds the
    /// configured cap, `Ok(None)` when sufficient budget is occupied or queued
    /// ahead, or `Ok(Some(lease))` on success.
    #[cfg(test)]
    fn try_reserve(&self, bytes: u64) -> Result<Option<BudgetLease>, BudgetError> {
        self.check_cap(bytes)?;
        Ok(self.try_reserve_unchecked(bytes))
    }

    /// Block in FIFO waiter order until `bytes` can be reserved within the
    /// configured cap or `cancel` triggers. Returns
    /// `Err(BudgetError::ExceedsCap)` immediately if `bytes` exceeds the cap.
    pub fn reserve_blocking(
        &self,
        bytes: u64,
        cancel: &CancelToken,
    ) -> Result<BudgetLease, BudgetError> {
        self.check_cap(bytes)?;
        if cancel.is_cancelled() {
            return Err(BudgetError::Cancelled);
        }
        if let Some(lease) = self.try_reserve_unchecked(bytes) {
            return Ok(lease);
        }

        let wake_inner = Arc::clone(&self.inner);
        let _cancel_guard = cancel.on_cancel_guarded(move || {
            let _lock = lock_unpoisoned(&wake_inner.state);
            wake_inner.cvar.notify_all();
        });

        // Declared BEFORE `state` so on cancel/panic `state` drops first and
        // `WaiterGuard::drop` never re-locks `self.inner.state` while held.
        let mut waiter_guard = WaiterGuard {
            inner: &self.inner,
            ticket: None,
        };

        let mut state = lock_unpoisoned(&self.inner.state);
        if cancel.is_cancelled() {
            return Err(BudgetError::Cancelled);
        }
        let ticket = state.enqueue_waiter();
        waiter_guard.ticket = Some(ticket);

        let wake_next = loop {
            if cancel.is_cancelled() {
                return Err(BudgetError::Cancelled);
            }
            if let Some(wake_next) = state.try_acquire_ticket(ticket, bytes) {
                waiter_guard.ticket = None;
                break wake_next;
            }
            state = crate::sync::wait_unpoisoned(&self.inner.cvar, state);
        };
        drop(state);
        if wake_next {
            self.inner.cvar.notify_all();
        }
        Ok(self.make_lease(bytes))
    }
}

/// RAII lease releasing reserved decode working memory back to
/// [`DecodeBudgetTracker`] on drop.
pub struct BudgetLease {
    inner: Arc<TrackerInner>,
    bytes: u64,
}

#[cfg(test)]
impl BudgetLease {
    /// Number of bytes held by this lease.
    const fn bytes(&self) -> u64 {
        self.bytes
    }
}

impl Drop for BudgetLease {
    fn drop(&mut self) {
        let wake = lock_unpoisoned(&self.inner.state).release(self.bytes);
        if wake {
            self.inner.cvar.notify_all();
        }
    }
}

#[cfg(test)]
#[path = "budget_tests.rs"]
mod tests;
