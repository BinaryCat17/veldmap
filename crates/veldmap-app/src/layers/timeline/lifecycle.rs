//! Bounded LRU open-epoch lifecycle, cancellation, and eviction for
//! [`TimelineLayerData`].

use veldmap_core::sync::CancelToken;
use veldmap_core::tile::StreamKey;

use super::epoch::{
    CompletedEpochOpen, LoadingEpochBuildContext, PendingEpochLoad, TimelineEpochContent,
    TimelineEpochState,
};
use super::{MAX_OPEN_TIMELINE_EPOCHS, TimelineLayerData};

impl TimelineLayerData {
    /// Record all `SourceId`s and `StreamKey`s belonging to a newly opened
    /// epoch so later LRU eviction does not prevent full cache purge on layer
    /// removal or workspace reset.
    fn record_opened_content(&mut self, content: &TimelineEpochContent) {
        content.for_each_asset(|a| {
            let src = a.source_id();
            if !self.seen_source_ids.contains(&src) {
                self.seen_source_ids.push(src);
            }
            let sk = a.meta().stream_key();
            if !self.seen_stream_keys.contains(&sk) {
                self.seen_stream_keys.push(sk);
            }
        });
    }

    fn next_use_seq(&mut self) -> u64 {
        let seq = self.use_seq;
        self.use_seq = self.use_seq.saturating_add(1);
        seq
    }

    /// Cancel/evict unneeded epochs and transition any `Unloaded` needed epochs
    /// into `Loading`, returning `(to_load, cancelled_streams)`.
    pub(in crate::layers) fn take_epochs_to_load(
        &mut self,
        workspace_cancel: &CancelToken,
        mut alloc_open_seq: impl FnMut() -> u64,
    ) -> (Vec<PendingEpochLoad>, Vec<StreamKey>) {
        let cancelled_streams = self.trim_and_cancel_unneeded();
        let needed = self.needed_epoch_indices();
        let mut to_load = Vec::new();
        for epoch_idx in needed {
            let Some(epoch) = self.epochs.get_mut(epoch_idx) else {
                continue;
            };
            if matches!(epoch.state, TimelineEpochState::Unloaded) {
                let open_seq = alloc_open_seq();
                let cancel = workspace_cancel.child_token();
                epoch.state = TimelineEpochState::Loading {
                    open_seq,
                    cancel: cancel.clone(),
                };
                to_load.push(PendingEpochLoad {
                    epoch_idx,
                    open_seq,
                    source: epoch.source.clone(),
                    cancel,
                });
            }
        }
        (to_load, cancelled_streams)
    }

    /// Mark an epoch failed if `(epoch_idx, open_seq)` still matches its active
    /// `Loading` state.
    pub(in crate::layers) fn mark_epoch_failed(
        &mut self,
        epoch_idx: usize,
        open_seq: u64,
        error: String,
    ) -> bool {
        let Some(epoch) = self.epochs.get_mut(epoch_idx) else {
            return false;
        };
        if matches!(epoch.state, TimelineEpochState::Loading { open_seq: s, .. } if s == open_seq) {
            epoch.state = TimelineEpochState::Failed(error);
            true
        } else {
            false
        }
    }

    /// Inspect style and label context for `(epoch_idx, open_seq)` if it still
    /// matches the active `Loading` state.
    pub(in crate::layers) fn loading_epoch_build_context(
        &self,
        epoch_idx: usize,
        open_seq: u64,
    ) -> Option<LoadingEpochBuildContext> {
        let epoch = self.epochs.get(epoch_idx)?;
        if !matches!(epoch.state, TimelineEpochState::Loading { open_seq: s, .. } if s == open_seq)
        {
            return None;
        }
        Some(LoadingEpochBuildContext {
            label: epoch.label.clone(),
            single_style: self.single_style.clone(),
            band_math_style: self.band_math_style.clone(),
            recipe_preset: self.recipe_preset,
        })
    }

    /// Commit an epoch open outcome if `(epoch_idx, open_seq)` still matches
    /// the active `Loading` state. Returns `Some(CompletedEpochOpen)` if the
    /// epoch state transitioned, or `None` if superseded/stale.
    pub(in crate::layers) fn complete_epoch_open(
        &mut self,
        epoch_idx: usize,
        open_seq: u64,
        outcome: Result<TimelineEpochContent, String>,
    ) -> Option<CompletedEpochOpen> {
        let is_matching = self.epochs.get(epoch_idx).is_some_and(
            |e| matches!(e.state, TimelineEpochState::Loading { open_seq: s, .. } if s == open_seq),
        );
        if !is_matching {
            return None;
        }
        match outcome {
            Ok(content) => {
                let opened_single = matches!(content, TimelineEpochContent::Single { .. });
                if self.last_known_footprint.is_none() {
                    self.last_known_footprint = content.footprint();
                }
                self.record_opened_content(&content);
                let seq = self.next_use_seq();
                if let Some(epoch) = self.epochs.get_mut(epoch_idx) {
                    epoch.state = TimelineEpochState::Ready {
                        content,
                        last_used_seq: seq,
                    };
                }
                let evicted_streams = self.trim_and_cancel_unneeded();
                let first_ready_fly_to = if self.fly_to_on_first_ready {
                    self.fly_to_on_first_ready = false;
                    Some(self.footprint())
                } else {
                    None
                };
                Some(CompletedEpochOpen {
                    opened_single,
                    evicted_streams,
                    first_ready_fly_to,
                })
            }
            Err(err) => {
                if let Some(epoch) = self.epochs.get_mut(epoch_idx) {
                    epoch.state = TimelineEpochState::Failed(err);
                }
                Some(CompletedEpochOpen {
                    opened_single: false,
                    evicted_streams: Vec::new(),
                    first_ready_fly_to: None,
                })
            }
        }
    }

    pub(in crate::layers) fn cancel_all_loading(&mut self) {
        for epoch in &mut self.epochs {
            if let TimelineEpochState::Loading { cancel, .. } = &epoch.state {
                cancel.cancel();
                epoch.state = TimelineEpochState::Unloaded;
            }
        }
    }

    /// Cancel in-flight opens for epochs no longer in `needed_epoch_indices()`
    /// and evict oldest non-needed ready epochs above [`MAX_OPEN_TIMELINE_EPOCHS`],
    /// returning the `StreamKey`s of unneeded ready epochs so the manager can
    /// cancel their decode jobs (while intentionally leaving `GpuTileCache` warm).
    fn trim_and_cancel_unneeded(&mut self) -> Vec<StreamKey> {
        let needed = self.needed_epoch_indices();
        let mut cancelled_streams = Vec::new();

        for (idx, epoch) in self.epochs.iter_mut().enumerate() {
            if needed.contains(&idx) {
                continue;
            }
            match &mut epoch.state {
                TimelineEpochState::Loading { cancel, .. } => {
                    cancel.cancel();
                    epoch.state = TimelineEpochState::Unloaded;
                }
                TimelineEpochState::Ready { content, .. } => {
                    content.clear_wanted();
                    content.for_each_asset(|a| {
                        let sk = a.meta().stream_key();
                        if !cancelled_streams.contains(&sk) {
                            cancelled_streams.push(sk);
                        }
                    });
                }
                TimelineEpochState::Unloaded | TimelineEpochState::Failed(_) => {}
            }
        }

        // Enforce bounded LRU of open epochs (never evicting needed epochs;
        // every non-needed ready victim's streams were already recorded above).
        loop {
            let ready_count = self
                .epochs
                .iter()
                .filter(|e| matches!(e.state, TimelineEpochState::Ready { .. }))
                .count();
            if ready_count <= MAX_OPEN_TIMELINE_EPOCHS {
                break;
            }
            let victim = self
                .epochs
                .iter()
                .enumerate()
                .filter(|(idx, e)| {
                    !needed.contains(idx) && matches!(e.state, TimelineEpochState::Ready { .. })
                })
                .min_by_key(|(_, e)| match &e.state {
                    TimelineEpochState::Ready { last_used_seq, .. } => *last_used_seq,
                    _ => u64::MAX,
                })
                .map(|(idx, _)| idx);
            let Some(victim_idx) = victim else {
                break;
            };
            self.epochs[victim_idx].state = TimelineEpochState::Unloaded;
        }

        cancelled_streams
    }

    /// Touch `last_used_seq` on all currently needed ready epochs so LRU
    /// preserves active, ref, and adjacent epochs.
    pub(super) fn touch_needed_ready(&mut self) {
        let needed = self.needed_epoch_indices();
        for idx in needed {
            let seq = self.next_use_seq();
            if let Some(epoch) = self.epochs.get_mut(idx)
                && let TimelineEpochState::Ready { last_used_seq, .. } = &mut epoch.state
            {
                *last_used_seq = seq;
            }
        }
    }
}
