//! Fixed host-RAM-scaled 64 KiB O(1) LRU block pool and upfront async memory
//! permit tracker for pinned HTTP Range prefetch batches.

use std::sync::{Arc, Mutex};

use tokio::sync::Notify;
use veldmap_core::budget::{FifoByteLedger, WaitTicket};
use veldmap_core::io::IoError;
use veldmap_core::sync::{CancelToken, lock_unpoisoned};
use veldmap_core::tile::TileCache;

/// Fixed aligned block size (`64 KiB`) for HTTP Range caching and singleflight.
pub const RANGE_BLOCK_SIZE: usize = 64 * 1024;

/// Cache key inside the shared [`RangeBlockPool`].
///
/// Sources with a validated strong RFC 9110 ETag share immutable blocks across
/// re-opens via [`Self::Strong`]; sources with missing or weak (`W/"..."`) ETags
/// are strictly isolated per open instance via [`Self::Isolated`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum BlockPoolKey {
    Strong {
        canonical_url: Arc<str>,
        strong_etag: Arc<str>,
        block_idx: u64,
    },
    Isolated {
        instance_id: u64,
        block_idx: u64,
    },
}

/// Thread-safe O(1) LRU cache of aligned 64 KiB HTTP Range blocks bounded by
/// `MemoryBudget::range_block_pool_bytes`.
pub(crate) struct RangeBlockPool {
    inner: Mutex<TileCache<BlockPoolKey, Arc<[u8]>>>,
}

impl RangeBlockPool {
    pub(crate) fn new(cap_bytes: usize) -> Self {
        let clamped = if cap_bytes == 0 {
            0
        } else {
            cap_bytes.max(RANGE_BLOCK_SIZE)
        };
        Self {
            inner: Mutex::new(TileCache::new(clamped)),
        }
    }

    pub(crate) fn get(&self, key: &BlockPoolKey) -> Option<Arc<[u8]>> {
        lock_unpoisoned(&self.inner).get(key).cloned()
    }

    pub(crate) fn insert(&self, key: BlockPoolKey, data: Arc<[u8]>) {
        let len = data.len();
        let _evicted = lock_unpoisoned(&self.inner).insert(key, data, len);
    }

    #[cfg(test)]
    fn stats(&self) -> (usize, usize) {
        let inner = lock_unpoisoned(&self.inner);
        (inner.len(), inner.total_bytes())
    }
}

/// RAII waiter guard removing a queued ticket from [`FifoByteLedger`] on early
/// cancel or future drop and waking remaining waiters outside the lock so
/// dropping the head waiter never stalls tasks queued behind it.
struct PrefetchWaiterGuard<'a> {
    budget: &'a PrefetchBudget,
    ticket: Option<WaitTicket>,
}

impl PrefetchWaiterGuard<'_> {
    fn disarm(&mut self) {
        self.ticket = None;
    }
}

impl Drop for PrefetchWaiterGuard<'_> {
    fn drop(&mut self) {
        let Some(ticket) = self.ticket.take() else {
            return;
        };
        let wake = lock_unpoisoned(&self.budget.state).cancel_waiter(ticket);
        if wake {
            self.budget.notify.notify_waiters();
        }
    }
}

/// Async cancel-aware FIFO memory permit tracker bounding pinned coalesced
/// prefetch bytes across concurrent remote COG tile fetches.
pub(crate) struct PrefetchBudget {
    cap_bytes: usize,
    state: Mutex<FifoByteLedger>,
    notify: Notify,
}

impl PrefetchBudget {
    pub(crate) fn new(cap_bytes: usize) -> Self {
        let cap_bytes = cap_bytes.max(RANGE_BLOCK_SIZE);
        Self {
            cap_bytes,
            state: Mutex::new(FifoByteLedger::new(cap_bytes as u64)),
            notify: Notify::new(),
        }
    }

    pub(crate) const fn cap_bytes(&self) -> usize {
        self.cap_bytes
    }

    pub(crate) async fn reserve(
        self: &Arc<Self>,
        bytes: usize,
        cancel: &CancelToken,
    ) -> Result<PrefetchBudgetLease, IoError> {
        if bytes == 0 {
            return Ok(PrefetchBudgetLease {
                budget: Arc::clone(self),
                bytes: 0,
            });
        }
        if bytes > self.cap_bytes {
            return Err(IoError::InvalidInput(format!(
                "remote prefetch batch ({bytes} B) exceeds cap ({} B)",
                self.cap_bytes
            )));
        }
        if cancel.is_cancelled() {
            return Err(IoError::Cancelled);
        }

        let bytes_u64 = bytes as u64;
        // Fast path when no waiters are queued and capacity is available;
        // otherwise enqueue a FIFO ticket so smaller batches cannot starve a
        // waiting multi-megabyte prefetch.
        let ticket = {
            let mut st = lock_unpoisoned(&self.state);
            if st.try_acquire_now(bytes_u64) {
                return Ok(PrefetchBudgetLease {
                    budget: Arc::clone(self),
                    bytes,
                });
            }
            st.enqueue_waiter()
        };
        let mut waiter_guard = PrefetchWaiterGuard {
            budget: self,
            ticket: Some(ticket),
        };

        loop {
            if cancel.is_cancelled() {
                return Err(IoError::Cancelled);
            }
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let granted = lock_unpoisoned(&self.state).try_acquire_ticket(ticket, bytes_u64);
            if let Some(wake_next) = granted {
                waiter_guard.disarm();
                if wake_next {
                    self.notify.notify_waiters();
                }
                return Ok(PrefetchBudgetLease {
                    budget: Arc::clone(self),
                    bytes,
                });
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(IoError::Cancelled),
                _ = notified => {}
            }
        }
    }
}

/// RAII lease releasing reserved pinned prefetch bytes on drop.
pub(crate) struct PrefetchBudgetLease {
    budget: Arc<PrefetchBudget>,
    bytes: usize,
}

impl PrefetchBudgetLease {
    /// Split `bytes` (clamped to `self.bytes`) out into an independent child
    /// lease without releasing or re-acquiring from [`PrefetchBudget`].
    pub(crate) fn split(&mut self, bytes: usize) -> Self {
        let take = bytes.min(self.bytes);
        self.bytes -= take;
        Self {
            budget: Arc::clone(&self.budget),
            bytes: take,
        }
    }
}

impl Drop for PrefetchBudgetLease {
    fn drop(&mut self) {
        if self.bytes == 0 {
            return;
        }
        let wake = lock_unpoisoned(&self.budget.state).release(self.bytes as u64);
        if wake {
            self.budget.notify.notify_waiters();
        }
    }
}

#[cfg(test)]
#[path = "pool_tests.rs"]
mod tests;
