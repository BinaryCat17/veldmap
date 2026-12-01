//! Bounded LRU open-epoch lifecycle, cancellation, and eviction for
//! [`TimelineLayerData`], backed by [`super::super::slot_cache::AsyncSlotCache`].

use std::collections::HashSet;

use veldmap_core::sync::CancelToken;
use veldmap_core::tile::StreamKey;

use super::super::scene_content::SceneContent;
use super::TimelineLayerData;
use super::epoch::{
    CompletedEpochOpen, LoadingEpochBuildContext, PendingEpochLoad, ReadyTimelineEpoch,
    TimelineEpochComplete,
};

impl TimelineLayerData {
    /// Cancel/evict unneeded epochs and transition any `Unloaded` needed epochs
    /// into `Loading`, returning `(to_load, cancelled_streams)`.
    ///
    /// When `skip_remote` is `true` (Offline Mode or `Pause / Metered`),
    /// unloaded remote epochs are left cleanly `Unloaded` without allocating
    /// tokens or bumping `overlay_rev`, while local epochs still open offline.
    pub(in crate::layers) fn take_epochs_to_load(
        &mut self,
        skip_remote: bool,
        workspace_cancel: &CancelToken,
        mut alloc_open_seq: impl FnMut() -> u64,
    ) -> (Vec<PendingEpochLoad>, Vec<StreamKey>) {
        let cancelled_streams = self.trim_and_cancel_unneeded();
        let needed = self.needed_epoch_indices();
        let mut to_load = Vec::new();
        for epoch_idx in needed {
            let Some(source) = self.epochs.get(epoch_idx).map(|e| e.source.clone()) else {
                continue;
            };
            if skip_remote && source.is_remote() {
                continue;
            }
            if !self.slots.is_unloaded(&epoch_idx) {
                continue;
            }
            let open_seq = alloc_open_seq();
            let Some(cancel) = self.slots.begin_load(epoch_idx, open_seq, workspace_cancel) else {
                break;
            };
            to_load.push(PendingEpochLoad {
                epoch_idx,
                open_seq,
                source,
                cancel,
            });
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
        self.slots.complete_err(&epoch_idx, open_seq, error)
    }

    /// Inspect style and label context for `(epoch_idx, open_seq)` if it still
    /// matches the active `Loading` state.
    pub(in crate::layers) fn loading_epoch_build_context(
        &self,
        epoch_idx: usize,
        open_seq: u64,
    ) -> Option<LoadingEpochBuildContext> {
        let epoch = self.epochs.get(epoch_idx)?;
        if !self.slots.has_loading_seq(&epoch_idx, open_seq) {
            return None;
        }
        Some(LoadingEpochBuildContext {
            label: epoch.label.clone(),
            single_style: self.single_style.clone(),
            needs_band_math_style: self.band_math_style.is_none(),
            recipe_id: self.recipe_id.clone(),
            qa_schema: self.qa_schema.clone(),
        })
    }

    /// Commit an epoch open outcome if `(epoch_idx, open_seq)` still matches
    /// the active `Loading` state. Returns `Some(CompletedEpochOpen)` if the
    /// epoch state transitioned, or `None` if superseded/stale.
    pub(in crate::layers) fn complete_epoch_open(
        &mut self,
        epoch_idx: usize,
        open_seq: u64,
        outcome: TimelineEpochComplete,
    ) -> Option<CompletedEpochOpen> {
        if !self.slots.has_loading_seq(&epoch_idx, open_seq) {
            return None;
        }
        match outcome {
            TimelineEpochComplete::Ready(ready) => {
                let ReadyTimelineEpoch {
                    content,
                    initial_single_style,
                    initial_band_math_style,
                } = *ready;
                let opened_single = matches!(content, SceneContent::Single(_));
                if self.single_layer_style.is_none()
                    && let Some(style) = initial_single_style
                {
                    self.single_layer_style = Some(style);
                }
                if self.band_math_style.is_none()
                    && let Some(style) = initial_band_math_style
                {
                    self.band_math_style = Some(style);
                }
                if self.last_known_footprint.is_none() {
                    self.last_known_footprint = content.footprint();
                }
                content.record_seen_into(&mut self.slots);
                let pinned: HashSet<usize> = self.needed_epoch_indices().into_iter().collect();
                let mut evicted_streams = Vec::new();
                if let Ok(evicted) = self
                    .slots
                    .complete_ok(epoch_idx, open_seq, content, &pinned)
                {
                    for (_, evicted_content) in evicted {
                        self.cancel_stats_if_evicted(&evicted_content);
                        evicted_content.for_each_asset(|a| {
                            let sk = a.meta().stream_key();
                            if !evicted_streams.contains(&sk) {
                                evicted_streams.push(sk);
                            }
                        });
                    }
                }
                for sk in self.trim_and_cancel_unneeded() {
                    if !evicted_streams.contains(&sk) {
                        evicted_streams.push(sk);
                    }
                }
                let first_ready_fly_to = if self.fly_to_on_first_ready {
                    self.fly_to_on_first_ready = false;
                    Some(self.footprint())
                } else {
                    None
                };
                Some(CompletedEpochOpen {
                    opened_single,
                    deferred: false,
                    evicted_streams,
                    first_ready_fly_to,
                })
            }
            TimelineEpochComplete::Deferred => {
                let _ = self.slots.defer_retry(&epoch_idx, open_seq);
                Some(CompletedEpochOpen {
                    opened_single: false,
                    deferred: true,
                    evicted_streams: Vec::new(),
                    first_ready_fly_to: None,
                })
            }
            TimelineEpochComplete::Failed(err) => {
                let _ = self.slots.complete_err(&epoch_idx, open_seq, err);
                Some(CompletedEpochOpen {
                    opened_single: false,
                    deferred: false,
                    evicted_streams: Vec::new(),
                    first_ready_fly_to: None,
                })
            }
        }
    }

    pub(in crate::layers) fn cancel_all_loading(&mut self) {
        self.slots.cancel_all_loading();
    }

    /// Cancel only in-flight remote epoch opens (`Pause / Metered`), leaving
    /// local file epoch opens completely untouched.
    pub(in crate::layers) fn cancel_remote_loading(&mut self) {
        let local_indices: HashSet<usize> = self
            .epochs
            .iter()
            .enumerate()
            .filter(|(_, ep)| !ep.source.is_remote())
            .map(|(idx, _)| idx)
            .collect();
        self.slots.cancel_loading_except(&local_indices);
    }

    /// Cancel in-flight opens for epochs no longer in `needed_epoch_indices()`
    /// and evict oldest non-needed ready epochs above [`super::MAX_OPEN_TIMELINE_EPOCHS`],
    /// returning the `StreamKey`s of unneeded ready epochs so the manager can
    /// cancel their decode jobs (while intentionally leaving `GpuTileCache` warm).
    fn trim_and_cancel_unneeded(&mut self) -> Vec<StreamKey> {
        let pinned: HashSet<usize> = self.needed_epoch_indices().into_iter().collect();
        self.slots.cancel_loading_except(&pinned);

        let mut cancelled_streams = Vec::new();
        for (&idx, content) in self.slots.ready_iter_mut() {
            if pinned.contains(&idx) {
                continue;
            }
            content.clear_wanted();
            content.for_each_asset(|a| {
                let sk = a.meta().stream_key();
                if !cancelled_streams.contains(&sk) {
                    cancelled_streams.push(sk);
                }
            });
        }

        let evicted = self.slots.evict_excess(&pinned);
        for (_, evicted_content) in evicted {
            self.cancel_stats_if_evicted(&evicted_content);
            evicted_content.for_each_asset(|a| {
                let sk = a.meta().stream_key();
                if !cancelled_streams.contains(&sk) {
                    cancelled_streams.push(sk);
                }
            });
        }

        cancelled_streams
    }

    /// Touch `last_used_seq` on all currently needed ready epochs so LRU
    /// preserves active, ref, and adjacent epochs.
    pub(super) fn touch_needed_ready(&mut self) {
        let needed = self.needed_epoch_indices();
        self.slots.touch_all(needed.iter());
    }
}
