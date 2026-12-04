//! Priority-evicting, byte-bounded job queue backing [`super::DecodePool`],
//! ordering tile decodes by pinned root, center-first coarse progressive
//! ancestors, and center-first leaves (breaking ties coarsest-first).

use veldmap_core::sync::CancelToken;
use veldmap_core::tile::{BandKey, PixelFormat, SourceId, StreamKey, TileKey, TilePriority};

/// Deduplication and scheduling identity for a [`DecodeJob`], cleanly
/// distinguishing remote opens, interactive cursor probes, background
/// band-statistics scans, single-tile fast jobs, and `StreamKey`-scoped bulk
/// cascade jobs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DecodeJobKey {
    Open(u64),
    ClickInspect(u64),
    Probe {
        source: SourceId,
        band: BandKey,
        format: PixelFormat,
        decode_rev: u32,
        x: u32,
        y: u32,
    },
    BandStats {
        source: SourceId,
        band: BandKey,
        layer_tag: u64,
    },
    Tile(TileKey),
    Pass(StreamKey),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct DecodeJobPriority {
    key: DecodeJobKey,
    tile_priority: TilePriority,
}

impl DecodeJobKey {
    const fn priority_tier(self) -> u8 {
        match self {
            Self::Open(_) => 0,
            Self::ClickInspect(_) => 1,
            Self::Probe { .. } => 2,
            Self::BandStats { .. } => 3,
            Self::Tile(_) => 4,
            Self::Pass(_) => 5,
        }
    }
}

impl Ord for DecodeJobPriority {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        let tier_cmp = self.key.priority_tier().cmp(&other.key.priority_tier());
        if tier_cmp != std::cmp::Ordering::Equal {
            return tier_cmp;
        }
        match (self.key, other.key) {
            (DecodeJobKey::Open(a), DecodeJobKey::Open(b)) => a.cmp(&b),
            (DecodeJobKey::ClickInspect(a), DecodeJobKey::ClickInspect(b)) => a.cmp(&b),
            (
                DecodeJobKey::Probe {
                    source: s1,
                    band: b1,
                    format: f1,
                    decode_rev: r1,
                    x: x1,
                    y: y1,
                },
                DecodeJobKey::Probe {
                    source: s2,
                    band: b2,
                    format: f2,
                    decode_rev: r2,
                    x: x2,
                    y: y2,
                },
            ) => (s1, b1, f1, r1, x1, y1).cmp(&(s2, b2, f2, r2, x2, y2)),
            (
                DecodeJobKey::BandStats {
                    source: s1,
                    band: b1,
                    layer_tag: l1,
                },
                DecodeJobKey::BandStats {
                    source: s2,
                    band: b2,
                    layer_tag: l2,
                },
            ) => (s1, b1, l1).cmp(&(s2, b2, l2)),
            (DecodeJobKey::Tile(a), DecodeJobKey::Tile(b)) => self
                .tile_priority
                .order_key(a)
                .cmp(&other.tile_priority.order_key(b)),
            (DecodeJobKey::Pass(a), DecodeJobKey::Pass(b)) => a.cmp(&b),
            _ => std::cmp::Ordering::Equal,
        }
    }
}

impl PartialOrd for DecodeJobPriority {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl DecodeJobKey {
    /// Coarseness rank (smaller = higher priority). Open, Pass, Probe, and
    /// BandStats jobs run at equal rank `0` and never evict one another or root
    /// tiles.
    #[cfg(test)]
    pub(super) const fn coarseness_rank(self) -> u8 {
        match self {
            Self::Tile(key) => key.scheme.coarseness_rank(key.level),
            Self::Open(_)
            | Self::ClickInspect(_)
            | Self::Pass(_)
            | Self::Probe { .. }
            | Self::BandStats { .. } => 0,
        }
    }
}

/// Return whether an incoming `(inc_key, inc_prio)` job is allowed to evict a
/// queued `(vic_key, vic_prio)` job under queue cap / byte-budget pressure.
///
/// Never evicts non-tile control jobs (`Open`, `ClickInspect`, `Probe`,
/// `BandStats`, `Pass`) or root `Tile` jobs (`vic_prio.is_pinned_root` or
/// `coarseness_rank == 0`). For two `Tile` jobs, uses a strict comparison on
/// `(tier, dist_rank, coarseness_rank)` (omitting `(x, y)` to prevent
/// equal-priority churn).
const fn can_evict_victim(
    inc_key: DecodeJobKey,
    inc_prio: TilePriority,
    vic_key: DecodeJobKey,
    vic_prio: TilePriority,
) -> bool {
    let DecodeJobKey::Tile(vic_tk) = vic_key else {
        return false;
    };
    let vic_coarse = vic_tk.scheme.coarseness_rank(vic_tk.level);
    if vic_prio.is_pinned_root || vic_coarse == 0 {
        return false;
    }
    match inc_key {
        DecodeJobKey::Tile(inc_tk) => {
            let inc_coarse = inc_tk.scheme.coarseness_rank(inc_tk.level);
            let inc_tuple = (inc_prio.tier(), inc_prio.dist_rank, inc_coarse);
            let vic_tuple = (vic_prio.tier(), vic_prio.dist_rank, vic_coarse);
            inc_tuple.0 < vic_tuple.0
                || (inc_tuple.0 == vic_tuple.0
                    && (inc_tuple.1 < vic_tuple.1
                        || (inc_tuple.1 == vic_tuple.1 && inc_tuple.2 < vic_tuple.2)))
        }
        DecodeJobKey::Open(_)
        | DecodeJobKey::ClickInspect(_)
        | DecodeJobKey::Probe { .. }
        | DecodeJobKey::BandStats { .. }
        | DecodeJobKey::Pass(_) => true,
    }
}

/// Single prioritized, byte-accounted CPU decode job submitted to
/// [`super::DecodePoolHandle`].
pub struct DecodeJob {
    pub key: DecodeJobKey,
    /// Scheduling priority for `DecodeJobKey::Tile` jobs (pinned root ->
    /// center-first coarse progressive ancestors -> center-first leaves).
    pub priority: TilePriority,
    /// Accounted payload/working bytes charged against `max_pending_bytes`.
    pub queued_bytes: usize,
    pub cancel: CancelToken,
    /// Decode closure executed on a worker thread inside `catch_unwind`.
    pub work: Box<dyn FnOnce() + Send + 'static>,
}

impl DecodeJob {
    /// Total deterministic priority key (smaller = dispatched first).
    pub(super) const fn priority_key(&self) -> DecodeJobPriority {
        DecodeJobPriority {
            key: self.key,
            tile_priority: self.priority,
        }
    }
}

/// Reason a [`DecodeJob`] was not admitted by [`super::DecodePoolHandle::try_submit`],
/// returning ownership of the rejected job so callers can clean up flight state
/// before dropping it.
pub enum SubmitError {
    Closed(DecodeJob),
    Cancelled(DecodeJob),
    Duplicate(DecodeJob),
    Full(DecodeJob),
}

impl std::fmt::Debug for SubmitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Closed(j) => f.debug_tuple("Closed").field(&j.key).finish(),
            Self::Cancelled(j) => f.debug_tuple("Cancelled").field(&j.key).finish(),
            Self::Duplicate(j) => f.debug_tuple("Duplicate").field(&j.key).finish(),
            Self::Full(j) => f.debug_tuple("Full").field(&j.key).finish(),
        }
    }
}

pub(super) struct DecodeQueue {
    jobs: Vec<DecodeJob>,
    queued_bytes: usize,
    max_pending_jobs: usize,
    max_pending_bytes: usize,
    pub(super) closed: bool,
}

impl DecodeQueue {
    pub(super) fn new(max_pending_jobs: usize, max_pending_bytes: usize) -> Self {
        Self {
            jobs: Vec::new(),
            queued_bytes: 0,
            max_pending_jobs: max_pending_jobs.max(1),
            max_pending_bytes,
            closed: false,
        }
    }

    #[cfg(test)]
    pub(super) fn jobs(&self) -> &[DecodeJob] {
        &self.jobs
    }

    #[cfg(test)]
    pub(super) const fn queued_bytes(&self) -> usize {
        self.queued_bytes
    }

    pub(super) fn is_empty(&self) -> bool {
        self.jobs.is_empty()
    }

    fn fits_incoming(
        &self,
        remaining_jobs: usize,
        remaining_bytes: usize,
        incoming_bytes: usize,
    ) -> bool {
        remaining_jobs == 0
            || (remaining_jobs < self.max_pending_jobs
                && remaining_bytes.saturating_add(incoming_bytes) <= self.max_pending_bytes)
    }

    fn push_job(&mut self, job: DecodeJob) {
        self.queued_bytes = self.queued_bytes.saturating_add(job.queued_bytes);
        self.jobs.push(job);
    }

    fn swap_remove_job(&mut self, idx: usize) -> DecodeJob {
        let job = self.jobs.swap_remove(idx);
        self.queued_bytes = self.queued_bytes.saturating_sub(job.queued_bytes);
        job
    }

    pub(super) fn drain_all(&mut self) -> Vec<DecodeJob> {
        self.queued_bytes = 0;
        std::mem::take(&mut self.jobs)
    }

    fn prune_cancelled(&mut self, to_drop: &mut Vec<DecodeJob>) {
        let mut i = 0;
        while i < self.jobs.len() {
            if self.jobs[i].cancel.is_cancelled() {
                let removed = self.swap_remove_job(i);
                to_drop.push(removed);
            } else {
                i += 1;
            }
        }
    }

    /// Plan eviction victims transactionally before mutating the queue so
    /// rejecting an incoming job never destroys valid queued jobs (always
    /// permitting a single job into an empty queue).
    fn plan_evictions(
        &self,
        key: DecodeJobKey,
        priority: TilePriority,
        incoming_bytes: usize,
    ) -> Option<Vec<usize>> {
        if self.fits_incoming(self.jobs.len(), self.queued_bytes, incoming_bytes) {
            return Some(Vec::new());
        }

        let mut candidates: Vec<(usize, DecodeJobPriority, usize)> = self
            .jobs
            .iter()
            .enumerate()
            .filter_map(|(idx, j)| {
                can_evict_victim(key, priority, j.key, j.priority).then_some((
                    idx,
                    j.priority_key(),
                    j.queued_bytes,
                ))
            })
            .collect();
        // Lowest-priority victim first (largest `DecodeJobPriority` tuple first).
        candidates.sort_by_key(|c| std::cmp::Reverse(c.1));

        let mut remaining_jobs = self.jobs.len();
        let mut remaining_bytes = self.queued_bytes;
        let mut victims = Vec::new();
        for (idx, _, bytes) in candidates {
            if self.fits_incoming(remaining_jobs, remaining_bytes, incoming_bytes) {
                break;
            }
            remaining_jobs -= 1;
            remaining_bytes = remaining_bytes.saturating_sub(bytes);
            victims.push(idx);
        }

        self.fits_incoming(remaining_jobs, remaining_bytes, incoming_bytes)
            .then_some(victims)
    }

    pub(super) fn admit_job(
        &mut self,
        job: DecodeJob,
        to_drop: &mut Vec<DecodeJob>,
    ) -> Result<(), SubmitError> {
        if self.closed {
            return Err(SubmitError::Closed(job));
        }
        self.prune_cancelled(to_drop);
        if self.jobs.iter().any(|j| j.key == job.key) {
            return Err(SubmitError::Duplicate(job));
        }
        let Some(mut victims) = self.plan_evictions(job.key, job.priority, job.queued_bytes) else {
            return Err(SubmitError::Full(job));
        };
        // Remove in descending index order so `swap_remove` never invalidates
        // earlier planned indices.
        victims.sort_unstable_by_key(|&idx| std::cmp::Reverse(idx));
        for idx in victims {
            to_drop.push(self.swap_remove_job(idx));
        }
        self.push_job(job);
        Ok(())
    }

    /// Pop the highest-priority uncancelled job, or drain all cancelled entries
    /// if none remain runnable.
    pub(super) fn pop_coarsest_or_drain_cancelled(
        &mut self,
    ) -> (Option<DecodeJob>, Vec<DecodeJob>) {
        let best_idx = self
            .jobs
            .iter()
            .enumerate()
            .filter(|(_, j)| !j.cancel.is_cancelled())
            .min_by_key(|(_, j)| j.priority_key())
            .map(|(i, _)| i);
        match best_idx {
            Some(i) => (Some(self.swap_remove_job(i)), Vec::new()),
            None => (None, self.drain_all()),
        }
    }
}
