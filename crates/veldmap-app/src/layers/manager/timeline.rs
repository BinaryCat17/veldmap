//! Multi-temporal `Timeline` layer open, edit dispatch, epoch synchronization,
//! and asynchronous epoch completion handling for [`OverlayManager`].

use super::super::asset::LayerOrigin;
use super::super::band_math::BandMathStyle;
use super::super::layer::{LayerKind, SingleRasterPartsInput, build_single_raster_parts};
use super::super::remote_opener::{OpenSlotError, OpenedSceneData, TimelineEpochOpenPayload};
use super::super::scene_content::SceneContent;
use super::super::stack::OverlayLayer;
use super::super::style::LayerStyle;
use super::super::timeline::{
    LoadingEpochBuildContext, PendingEpochLoad, ReadyTimelineEpoch, TimelineEpochComplete,
    TimelineLayerData, TimelineOpenRequest,
};
use super::super::{LayerId, OverlayIoEvent};
use super::{OverlayManager, OverlayMutation, TimelineEdit, alloc_seq};

impl OverlayManager {
    /// Create and insert a `LayerKind::Timeline` layer immediately, queuing
    /// non-blocking opens for its active epoch, comparison reference epoch (if
    /// any), and adjacent filtered prefetch epochs (`active_idx ± 1`).
    pub(crate) fn open_timeline(
        &mut self,
        request: TimelineOpenRequest,
    ) -> Result<(LayerId, OverlayMutation), String> {
        if request.epochs.is_empty() {
            return Err("timeline requires at least one epoch".to_owned());
        }
        let id = LayerId(alloc_seq(&mut self.next_layer_id));
        let layer = OverlayLayer::from_timeline(id, request);
        let mut mutation = OverlayMutation::default();
        let _ = self.insert_opened_layer(layer, &mut mutation);
        self.sync_timeline_epochs(id);
        Ok((id, mutation))
    }

    /// Apply a [`TimelineEdit`] to `id`, cancelling stale in-flight opens on
    /// scrub, keeping recently visited epochs warm in `GpuTileCache`, and
    /// queuing opens for newly active / adjacent epochs.
    pub(super) fn edit_timeline_layer(
        &mut self,
        id: LayerId,
        edit: TimelineEdit,
    ) -> OverlayMutation {
        match edit {
            TimelineEdit::SingleRaster(sr_edit) => {
                let (changed, superseded) =
                    self.stack.get_mut(id).map_or((false, Vec::new()), |layer| {
                        layer.apply_timeline_single_raster_edit(sr_edit)
                    });
                if changed
                    && matches!(
                        sr_edit,
                        super::SingleRasterEdit::CategoricalPalette(_)
                            | super::SingleRasterEdit::StretchPreset(_)
                            | super::SingleRasterEdit::SetNodataOverride(_)
                    )
                {
                    self.click_inspect.clear();
                }
                self.finish_nodata_superseded_edit(id, changed, superseded)
            }
            TimelineEdit::BandMath(bm_edit) => {
                let (changed, disabled_qa_streams) =
                    self.stack.get_mut(id).map_or((false, Vec::new()), |layer| {
                        layer.apply_timeline_band_math_edit(bm_edit)
                    });
                self.finish_band_math_edit(changed, disabled_qa_streams, bm_edit)
            }
            TimelineEdit::SetBlendT(blend_t) => {
                self.mutate_timeline_style(id, |tl| tl.set_blend_t(blend_t))
            }
            TimelineEdit::SetDiffStretchRange { min, max } => {
                self.mutate_timeline_style(id, |tl| tl.set_diff_stretch_range(min, max))
            }
            TimelineEdit::SetDiffColormap { colormap, invert } => {
                self.mutate_timeline_style(id, |tl| tl.set_diff_colormap(colormap, invert))
            }
            TimelineEdit::SetActiveEpoch(idx) => {
                self.mutate_timeline_and_sync(id, |tl| tl.set_active_epoch(idx))
            }
            TimelineEdit::StepEpoch(delta) => {
                self.mutate_timeline_and_sync(id, |tl| tl.step_epoch(delta))
            }
            TimelineEdit::RetryEpoch(idx) => {
                self.mutate_timeline_and_sync(id, |tl| tl.retry_epoch(idx))
            }
            TimelineEdit::SetCloudFilter(limit) => {
                self.mutate_timeline_and_sync(id, |tl| tl.set_cloud_filter(limit))
            }
            TimelineEdit::SetCompareMode(mode) => {
                self.mutate_timeline_and_sync(id, |tl| tl.set_compare_mode(mode))
            }
        }
    }

    fn mutate_timeline_style(
        &mut self,
        id: LayerId,
        mut f: impl FnMut(&mut TimelineLayerData) -> bool,
    ) -> OverlayMutation {
        self.mutate_layer(id, |layer| {
            if let LayerKind::Timeline(tl) = layer.kind_mut() {
                f(tl)
            } else {
                false
            }
        })
    }

    fn mutate_timeline_and_sync(
        &mut self,
        id: LayerId,
        mut f: impl FnMut(&mut TimelineLayerData) -> bool,
    ) -> OverlayMutation {
        let changed = self.stack.get_mut(id).is_some_and(|layer| {
            if let LayerKind::Timeline(tl) = layer.kind_mut() {
                f(tl)
            } else {
                false
            }
        });
        if changed {
            self.bump_overlay_rev();
            self.click_inspect.clear();
            self.sync_timeline_epochs(id);
            self.request_band_stats_if_needed(id);
        }
        OverlayMutation {
            changed,
            topology_changed: changed,
            ..OverlayMutation::default()
        }
    }

    pub(super) fn sync_timeline_epochs(&mut self, id: LayerId) {
        let mut to_spawn: Vec<PendingEpochLoad> = Vec::new();
        let mut cancelled_streams = Vec::new();
        let workspace_epoch = self.workspace_epoch;
        let workspace_cancel = self.workspace_cancel.clone();

        let halted = self.runtime.is_auto_streaming_halted();
        if let Some(layer) = self.stack.get_mut(id) {
            if !layer.is_visible() {
                layer.cancel_async_loading();
                self.bump_overlay_rev();
                return;
            }
            if let LayerKind::Timeline(tl) = layer.kind_mut() {
                let (pending, cancelled) =
                    tl.take_epochs_to_load(halted, &workspace_cancel, || {
                        alloc_seq(&mut self.next_async_open_seq)
                    });
                cancelled_streams = cancelled;
                to_spawn = pending;
            }
        }

        if !to_spawn.is_empty() || !cancelled_streams.is_empty() {
            self.bump_overlay_rev();
        }

        for sk in cancelled_streams {
            self.cancel_stream_if_unused(sk);
        }

        for load in to_spawn {
            let epoch_idx = load.epoch_idx;
            let open_seq = load.open_seq;
            if let Err(err) = self.remote_opener.begin_open_timeline_epoch(
                &self.runtime,
                workspace_epoch,
                id,
                load,
            ) && let Some(layer) = self.stack.get_mut(id)
                && let LayerKind::Timeline(tl) = layer.kind_mut()
                && tl.mark_epoch_failed(epoch_idx, open_seq, err)
            {
                self.bump_overlay_rev();
            }
        }
    }

    fn build_single_timeline_epoch_content(
        &mut self,
        mut input: SingleRasterPartsInput,
    ) -> (SceneContent, LayerStyle) {
        input.relaid = alloc_seq(&mut self.next_relaid);
        let (asset, style) = build_single_raster_parts(input);
        (SceneContent::Single(Box::new(asset)), style)
    }

    pub(super) fn handle_timeline_epoch_result(
        &mut self,
        payload: TimelineEpochOpenPayload,
        events: &mut Vec<OverlayIoEvent>,
        mutation: &mut OverlayMutation,
    ) {
        let TimelineEpochOpenPayload {
            layer_id,
            epoch_idx,
            open_seq,
            outcome,
            ..
        } = payload;

        // Verify layer & open_seq still match before allocating assets.
        let LoadingEpochBuildContext {
            label: epoch_label,
            single_style: saved_single_style,
            needs_band_math_style,
            recipe_id,
            qa_schema,
        } = {
            let Some(layer) = self.stack.get(layer_id) else {
                return;
            };
            let LayerKind::Timeline(tl) = layer.kind() else {
                return;
            };
            let Some(ctx) = tl.loading_epoch_build_context(epoch_idx, open_seq) else {
                return;
            };
            ctx
        };

        let built = match outcome {
            Ok(OpenedSceneData::LocalSingle {
                path,
                crs_override,
                source,
                frame,
            }) => {
                let (content, style) =
                    self.build_single_timeline_epoch_content(SingleRasterPartsInput {
                        name: epoch_label,
                        origin: LayerOrigin::Local { path },
                        source,
                        frame,
                        crs_override,
                        style: saved_single_style,
                        is_scl: false,
                        relaid: 0,
                    });
                TimelineEpochComplete::Ready(Box::new(ReadyTimelineEpoch {
                    content,
                    initial_single_style: Some(style),
                    initial_band_math_style: None,
                }))
            }
            Ok(OpenedSceneData::RemoteSingle {
                meta,
                prefetcher,
                source,
                frame,
            }) => {
                let is_scl = meta.is_scl;
                let (content, style) =
                    self.build_single_timeline_epoch_content(SingleRasterPartsInput {
                        name: epoch_label,
                        origin: LayerOrigin::Remote { meta, prefetcher },
                        source,
                        frame,
                        crs_override: None,
                        style: saved_single_style,
                        is_scl,
                        relaid: 0,
                    });
                TimelineEpochComplete::Ready(Box::new(ReadyTimelineEpoch {
                    content,
                    initial_single_style: Some(style),
                    initial_band_math_style: None,
                }))
            }
            Ok(OpenedSceneData::BandMath { bands, qa }) => {
                let ctx_label = format!("timeline {layer_id:?} epoch {epoch_idx}");
                match self.build_band_math_assets(bands, qa, &ctx_label) {
                    Ok((band_assets, qa_asset)) => {
                        let initial_band_math_style = needs_band_math_style.then(|| {
                            BandMathStyle::from_recipe_id(
                                recipe_id.as_deref().unwrap_or("ndvi"),
                                qa_schema,
                                qa_asset.is_some(),
                            )
                        });
                        TimelineEpochComplete::Ready(Box::new(ReadyTimelineEpoch {
                            content: SceneContent::BandSet {
                                bands: band_assets,
                                qa: qa_asset.map(Box::new),
                            },
                            initial_single_style: None,
                            initial_band_math_style,
                        }))
                    }
                    Err(err) => TimelineEpochComplete::Failed(err),
                }
            }
            Err(OpenSlotError::Busy | OpenSlotError::Offline) => TimelineEpochComplete::Deferred,
            Err(OpenSlotError::NotFound(err) | OpenSlotError::Failed(err)) => {
                TimelineEpochComplete::Failed(err)
            }
        };

        let completed = self.stack.get_mut(layer_id).and_then(|layer| {
            let LayerKind::Timeline(tl) = layer.kind_mut() else {
                return None;
            };
            tl.complete_epoch_open(epoch_idx, open_seq, built)
        });
        let Some(completed) = completed else {
            return;
        };

        self.bump_overlay_rev();
        for sk in completed.evicted_streams {
            self.cancel_stream_if_unused(sk);
        }
        if !completed.deferred {
            mutation.changed = true;
            mutation.topology_changed = true;
            if completed.opened_single {
                self.request_band_stats_if_needed(layer_id);
            }
            if let Some(bounds) = completed.first_ready_fly_to {
                events.push(OverlayIoEvent::TimelineOpened {
                    id: layer_id,
                    bounds,
                    fly_to: true,
                });
            }
        }
    }
}
