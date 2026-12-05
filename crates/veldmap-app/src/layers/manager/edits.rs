//! Typed overlay layer edit enums, [`OverlayMutation`] records, and stack /
//! stream / visibility / CRS-override mutations on [`OverlayManager`].

use veldmap_core::geo::FootprintBounds;
use veldmap_core::tile::{SourceId, TileStreamSpec};

use crate::colormap::{CategoricalPaletteId, ColormapId};
use crate::terrain::{ReliefBlendMode, ReliefMode};

use super::super::mosaic::CatalogMosaicEdit;
use super::super::opener::bind_frame_with_override;
use super::super::timeline::TimelineCompareMode;
use super::super::{CrsOverride, LayerId, StretchPreset};
use super::{OverlayManager, alloc_seq};

/// Kind-specific infallible edits for analytical terrain relief styling
/// (shared across single-file DEM/DSM layers and global `DemMosaic` layers).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum ReliefEdit {
    Mode(ReliefMode),
    BlendMode(ReliefBlendMode),
    SunAzimuth(f32),
    SunAltitude(f32),
    ZFactor(f32),
    SlopeMaxDeg(f32),
    Colormap { colormap: ColormapId, invert: bool },
    ElevRangeM { min_m: f32, max_m: f32 },
    ElevColormap { colormap: ColormapId, invert: bool },
}

/// Kind-specific infallible edits for `SingleRaster` overlay layers.
#[derive(Clone, Copy, Debug)]
pub(crate) enum SingleRasterEdit {
    StretchPreset(StretchPreset),
    StretchRange {
        min: f64,
        max: f64,
    },
    Colormap {
        colormap: ColormapId,
        invert: bool,
    },
    CategoricalPalette(CategoricalPaletteId),
    Relief(ReliefEdit),
    /// Decode-time user NoData / black-collar override (commit-only, never
    /// per-frame drag).
    SetNodataOverride(veldmap_core::tile::NodataOverride),
    /// Stretch/colormap/gamma edit forwarded to an active reversible local
    /// multispectral lens on this `SingleRaster` layer.
    LocalLensStyle(BandMathEdit),
}

/// Kind-specific infallible edits for `BandMath` overlay layers.
#[derive(Clone, Copy, Debug)]
pub(crate) enum BandMathEdit {
    SetStretchRange {
        min: f64,
        max: f64,
    },
    SetColormap {
        colormap: ColormapId,
        invert: bool,
    },
    SetRgbStretch {
        min: [f64; 3],
        max: [f64; 3],
        gamma: f32,
    },
    ResetStretch,
    SetQaMaskEnabled(bool),
    SetQaMaskBits(u32),
    SetQaDilationPx(u8),
}

/// Kind-specific infallible edits for `Timeline` overlay layers.
#[derive(Clone, Copy, Debug)]
pub(crate) enum TimelineEdit {
    SetActiveEpoch(usize),
    StepEpoch(i32),
    RetryEpoch(usize),
    SetCloudFilter(Option<f32>),
    SetCompareMode(TimelineCompareMode),
    SetBlendT(f32),
    SetDiffStretchRange { min: f64, max: f64 },
    SetDiffColormap { colormap: ColormapId, invert: bool },
    SingleRaster(SingleRasterEdit),
    BandMath(BandMathEdit),
}

/// Kind-specific infallible edits for global `DemMosaic` overlay layers.
#[derive(Clone, Copy, Debug)]
pub(crate) enum DemMosaicEdit {
    Relief(ReliefEdit),
    RetryFailed,
}

/// Typed infallible edit operation applied to an overlay layer via
/// [`OverlayManager::edit_layer`] / `SceneState::edit_overlay`.
#[derive(Clone, Debug)]
pub(crate) enum OverlayEdit {
    SetVisible(bool),
    SetOpacity(f32),
    MoveUp,
    MoveDown,
    Remove,
    SingleRaster(SingleRasterEdit),
    BandMath(BandMathEdit),
    Timeline(TimelineEdit),
    DemMosaic(DemMosaicEdit),
    CatalogMosaic(CatalogMosaicEdit),
}

/// Cache-purge side effects returned by [`OverlayManager`] mutations for
/// `SceneState` to apply cleanly to `GpuTileCache` and `PendingUploads`.
#[derive(Clone, Debug, Default)]
pub(crate) struct OverlayMutation {
    pub(crate) changed: bool,
    pub(crate) topology_changed: bool,
    pub(crate) purge_sources: Vec<SourceId>,
    /// Superseded `(source, spec)` streams (including old `decode_rev` roots)
    /// that `SceneState` should prune from `PendingUploads` on commit.
    pub(crate) prune_streams: Vec<(SourceId, TileStreamSpec)>,
}

impl OverlayManager {
    /// Reset intra-layer `EpochSwipe` back to `Single` on `id` only if that
    /// layer is currently in `EpochSwipe` mode, leaving `ScalarDiff` and
    /// `CrossFade` untouched.
    pub(crate) fn exit_epoch_swipe_if_active(&mut self, id: LayerId) -> OverlayMutation {
        let (changed, is_timeline, is_catalog) =
            self.stack
                .get_mut(id)
                .map_or((false, false, false), |layer| {
                    let changed = layer.exit_epoch_swipe_if_active();
                    let is_timeline = matches!(layer.kind(), super::LayerKind::Timeline(_));
                    let is_catalog = matches!(layer.kind(), super::LayerKind::CatalogMosaic(_));
                    (changed, is_timeline, is_catalog)
                });
        if !changed {
            return OverlayMutation::default();
        }
        self.bump_overlay_rev();
        self.click_inspect.clear();
        if is_timeline {
            self.sync_timeline_epochs(id);
            self.request_band_stats_if_needed(id);
        } else if is_catalog {
            self.sync_catalog_mosaic(id, true);
            self.runtime.request_reschedule();
        }
        OverlayMutation {
            changed: true,
            topology_changed: true,
            ..OverlayMutation::default()
        }
    }

    /// Move an existing layer to painter's-order index `target_idx` (used when
    /// asynchronously restored layers settle out of order).
    pub(crate) fn move_layer_to_index(
        &mut self,
        id: LayerId,
        target_idx: usize,
    ) -> OverlayMutation {
        let changed = self.stack.move_to_index(id, target_idx);
        if changed {
            self.bump_overlay_rev();
        }
        OverlayMutation {
            changed,
            ..OverlayMutation::default()
        }
    }

    /// Remove every loaded raster layer and cancel/fence any in-flight local or
    /// remote opens from the prior workspace (e.g., before loading a
    /// `.veldmap.json` project), returning purged `SourceId`s.
    pub(crate) fn clear_all(&mut self) -> OverlayMutation {
        self.workspace_cancel.cancel();
        self.workspace_cancel = self.runtime.shutdown.child_token();
        let new_epoch = self.runtime.bump_workspace_epoch();
        self.runtime.clear_hover_disk_tiles();
        self.remote_opener.clear_band_pool(new_epoch);
        self.click_inspect.clear();
        let ids: Vec<LayerId> = self.layer_ids();
        let mut combined = OverlayMutation::default();
        for id in ids {
            let m = self.remove_layer(id);
            combined.changed |= m.changed;
            combined.topology_changed |= m.topology_changed;
            combined.purge_sources.extend(m.purge_sources);
            combined.prune_streams.extend(m.prune_streams);
        }
        combined
    }

    /// Apply an infallible [`OverlayEdit`] to `id`, returning cache-purge and
    /// topology side effects for `SceneState`.
    pub(crate) fn edit_layer(&mut self, id: LayerId, edit: OverlayEdit) -> OverlayMutation {
        match edit {
            OverlayEdit::SetVisible(visible) => self.set_visible(id, visible),
            OverlayEdit::Remove => self.remove_layer(id),
            OverlayEdit::MoveUp => {
                let changed = self.stack.move_up(id);
                if changed {
                    self.bump_overlay_rev();
                    self.click_inspect.clear();
                }
                OverlayMutation {
                    changed,
                    ..OverlayMutation::default()
                }
            }
            OverlayEdit::MoveDown => {
                let changed = self.stack.move_down(id);
                if changed {
                    self.bump_overlay_rev();
                    self.click_inspect.clear();
                }
                OverlayMutation {
                    changed,
                    ..OverlayMutation::default()
                }
            }
            OverlayEdit::SetOpacity(opacity) => {
                self.mutate_layer(id, |layer| layer.set_opacity(opacity))
            }
            OverlayEdit::SingleRaster(sr_edit) => self.edit_single_raster_layer(id, sr_edit),
            OverlayEdit::BandMath(bm_edit) => self.edit_band_math_layer(id, bm_edit),
            OverlayEdit::Timeline(tl_edit) => self.edit_timeline_layer(id, tl_edit),
            OverlayEdit::DemMosaic(dm_edit) => self.edit_dem_mosaic_layer(id, dm_edit),
            OverlayEdit::CatalogMosaic(cm_edit) => self.edit_catalog_mosaic_layer(id, cm_edit),
        }
    }

    fn edit_single_raster_layer(
        &mut self,
        id: LayerId,
        sr_edit: SingleRasterEdit,
    ) -> OverlayMutation {
        let (changed, superseded) = self.stack.get_mut(id).map_or((false, Vec::new()), |layer| {
            layer.apply_single_raster_edit(sr_edit)
        });
        if changed
            && matches!(
                sr_edit,
                SingleRasterEdit::CategoricalPalette(_)
                    | SingleRasterEdit::StretchPreset(_)
                    | SingleRasterEdit::SetNodataOverride(_)
            )
        {
            self.click_inspect.clear();
        }
        self.finish_nodata_superseded_edit(id, changed, superseded)
    }

    pub(super) fn finish_nodata_superseded_edit(
        &mut self,
        id: LayerId,
        changed: bool,
        superseded: Vec<(SourceId, TileStreamSpec)>,
    ) -> OverlayMutation {
        if changed {
            self.bump_overlay_rev();
        }
        let topology_changed = !superseded.is_empty();
        let mut prune_streams = Vec::new();
        for (source_id, old_spec) in superseded {
            self.cursor.invalidate_source(source_id);
            self.prune_unused_stream_spec(source_id, old_spec, &mut prune_streams);
        }
        if changed && topology_changed {
            self.click_inspect.clear();
            self.request_band_stats_if_needed(id);
            self.runtime.request_reschedule();
        }
        OverlayMutation {
            changed,
            topology_changed,
            purge_sources: Vec::new(),
            prune_streams,
        }
    }

    fn edit_band_math_layer(&mut self, id: LayerId, bm_edit: BandMathEdit) -> OverlayMutation {
        let (changed, disabled_qa_streams) =
            self.stack.get_mut(id).map_or((false, Vec::new()), |layer| {
                layer.apply_band_math_edit(bm_edit)
            });
        self.finish_band_math_edit(changed, disabled_qa_streams, bm_edit)
    }

    pub(super) fn finish_band_math_edit(
        &mut self,
        changed: bool,
        disabled_qa_streams: Vec<veldmap_core::tile::StreamKey>,
        bm_edit: BandMathEdit,
    ) -> OverlayMutation {
        if changed {
            self.bump_overlay_rev();
        }
        for sk in disabled_qa_streams {
            self.cancel_stream_if_unused(sk);
        }
        if changed
            && matches!(
                bm_edit,
                BandMathEdit::SetQaMaskEnabled(_)
                    | BandMathEdit::SetQaMaskBits(_)
                    | BandMathEdit::SetQaDilationPx(_)
            )
        {
            self.click_inspect.clear();
        }
        OverlayMutation {
            changed,
            topology_changed: changed && matches!(bm_edit, BandMathEdit::SetQaMaskEnabled(_)),
            ..OverlayMutation::default()
        }
    }

    /// Rebind an existing layer's affine placement to `crs_override` (or reset
    /// to its embedded/sidecar CRS when `None`), bumping `relaid` to rebuild
    /// warp meshes without re-decoding image tiles.
    pub(crate) fn override_layer_crs(
        &mut self,
        id: LayerId,
        crs_override: Option<CrsOverride>,
    ) -> Result<(Option<FootprintBounds>, OverlayMutation), String> {
        let Some(layer) = self.stack.get_mut(id) else {
            return Err("layer no longer exists".to_owned());
        };
        let Some(asset) = layer.single_asset() else {
            return Err("only single-raster layers support per-layer CRS overrides".to_owned());
        };
        let source_id = asset.source_id();
        let frame = bind_frame_with_override(asset.source().description(), crs_override.as_ref())?;
        let relaid = alloc_seq(&mut self.next_relaid);
        layer.apply_rebound_frame(frame, crs_override, relaid);
        let footprint = layer.footprint();
        self.bump_overlay_rev();
        self.cursor.invalidate_source(source_id);
        self.click_inspect.clear();
        Ok((
            footprint,
            OverlayMutation {
                changed: true,
                ..OverlayMutation::default()
            },
        ))
    }

    /// Remove a layer from `LayerStack`, cancelling active jobs and returning
    /// its `SourceId`(s) for GPU/pending purge unless another layer still shares
    /// that exact content fingerprint.
    fn remove_layer(&mut self, id: LayerId) -> OverlayMutation {
        let Some(mut removed) = self.stack.remove(id) else {
            return OverlayMutation::default();
        };
        self.bump_overlay_rev();
        self.click_inspect.clear();
        removed.cancel_stats_job();
        removed.cancel_async_loading();
        if let Some(tok) = removed.take_reload_cancel() {
            tok.cancel();
        }
        let sources = removed.all_source_ids();
        let stream_keys = removed.all_stream_keys();
        let stream_specs = removed.active_stream_specs();
        let mut mutation = OverlayMutation {
            changed: true,
            topology_changed: true,
            ..OverlayMutation::default()
        };
        self.release_sources_and_streams(
            &sources,
            &stream_keys,
            &stream_specs,
            Some(0),
            &mut mutation.purge_sources,
            &mut mutation.prune_streams,
        );
        mutation
    }

    pub(super) fn set_visible(&mut self, id: LayerId, visible: bool) -> OverlayMutation {
        let (sources, stream_keys, stream_specs) = {
            let Some(layer) = self.stack.get_mut(id) else {
                return OverlayMutation::default();
            };
            if layer.is_visible() == visible {
                return OverlayMutation::default();
            }
            // Capture active stream specs BEFORE `set_visible(false)` clears
            // `DemMosaic::visible_geocells`, so `prune_unused_stream_spec`
            // sees every stream that was just hidden.
            let captured = (
                layer.all_source_ids(),
                layer.all_stream_keys(),
                layer.active_stream_specs(),
            );
            let _ = layer.set_visible(visible);
            if !visible {
                layer.cancel_async_loading();
            }
            captured
        };
        self.bump_overlay_rev();
        self.click_inspect.clear();
        let mut prune_streams = Vec::new();
        if !visible {
            let mut unused_gpu_purge = Vec::new();
            self.release_sources_and_streams(
                &sources,
                &stream_keys,
                &stream_specs,
                None,
                &mut unused_gpu_purge,
                &mut prune_streams,
            );
        } else {
            self.sync_timeline_epochs(id);
            // Defer DemMosaic geocell syncing to `build_and_schedule` so
            // `visible_geocells` refreshes for the current camera first
            // (avoiding HTTP opens for stale pre-hide geocells).
            self.runtime.request_reschedule();
            self.request_band_stats_if_needed(id);
        }
        OverlayMutation {
            changed: true,
            topology_changed: true,
            purge_sources: Vec::new(),
            prune_streams,
        }
    }

    pub(crate) fn set_layer_stream(
        &mut self,
        id: LayerId,
        spec: TileStreamSpec,
    ) -> Result<OverlayMutation, String> {
        let (changed, old_stream, old_spec, source_id, deactivated_lens) = {
            let Some(layer) = self.stack.get_mut(id) else {
                return Err("layer no longer exists".to_owned());
            };
            let Some(asset) = layer.single_asset() else {
                return Err(
                    "only single-raster layers support switching single-band streams".to_owned(),
                );
            };
            let prev_stream = asset.meta().stream_key();
            let prev_spec = asset.meta().spec;
            let source_id = asset.source_id();
            let (changed, deactivated_lens) = layer.set_active_stream(spec)?;
            (changed, prev_stream, prev_spec, source_id, deactivated_lens)
        };
        if !changed {
            return Ok(OverlayMutation::default());
        }
        self.bump_overlay_rev();
        self.cancel_stream_if_unused(old_stream);
        for sk in deactivated_lens {
            self.cancel_stream_if_unused(sk);
        }
        let mut prune_streams = Vec::new();
        self.prune_unused_stream_spec(source_id, old_spec, &mut prune_streams);
        self.cursor.invalidate_source(source_id);
        self.click_inspect.clear();
        self.request_band_stats_if_needed(id);
        self.runtime.request_reschedule();
        Ok(OverlayMutation {
            changed: true,
            topology_changed: true,
            purge_sources: Vec::new(),
            prune_streams,
        })
    }

    /// Activate, switch, or revert (`None`) a reversible local multispectral
    /// Lens inside a `SingleRaster` layer without duplicating `Arc<dyn RasterSource>`
    /// or losing `CRS Override` / `NodataOverride` / Disk Reload support.
    pub(crate) fn set_local_lens(
        &mut self,
        id: LayerId,
        spec: Option<super::super::LocalLensSpec>,
    ) -> Result<OverlayMutation, String> {
        let (changed, deactivated, source_id) = {
            let Some(layer) = self.stack.get_mut(id) else {
                return Err("layer no longer exists".to_owned());
            };
            let Some(asset) = layer.single_asset() else {
                return Err(
                    "local multispectral lenses apply only to single-raster layers".to_owned(),
                );
            };
            let source_id = asset.source_id();
            let (changed, deactivated) = layer.set_local_lens(spec)?;
            (changed, deactivated, source_id)
        };
        if !changed {
            return Ok(OverlayMutation::default());
        }
        self.bump_overlay_rev();
        for sk in deactivated {
            self.cancel_stream_if_unused(sk);
        }
        self.cursor.invalidate_source(source_id);
        self.click_inspect.clear();
        self.request_band_stats_if_needed(id);
        self.runtime.request_reschedule();
        Ok(OverlayMutation {
            changed: true,
            topology_changed: true,
            purge_sources: Vec::new(),
            prune_streams: Vec::new(),
        })
    }

    /// Assign or update one semantic band-role override (`▸ Raw Bands`) on a
    /// `SingleRaster` layer without forcing a Lens to activate while raw bands
    /// are displayed.
    pub(crate) fn set_local_band_role_override(
        &mut self,
        id: LayerId,
        override_entry: super::super::LocalBandRoleOverride,
    ) -> Result<OverlayMutation, String> {
        let (changed, deactivated, source_id, has_active_lens) = {
            let Some(layer) = self.stack.get_mut(id) else {
                return Err("layer no longer exists".to_owned());
            };
            let Some(asset) = layer.single_asset() else {
                return Err(
                    "local multispectral band roles apply only to single-raster layers".to_owned(),
                );
            };
            let source_id = asset.source_id();
            let (changed, deactivated) = layer.set_local_band_role_override(override_entry)?;
            let has_active_lens = layer.has_active_local_lens();
            (changed, deactivated, source_id, has_active_lens)
        };
        if !changed {
            return Ok(OverlayMutation::default());
        }
        self.bump_overlay_rev();
        for sk in deactivated {
            self.cancel_stream_if_unused(sk);
        }
        if has_active_lens {
            self.cursor.invalidate_source(source_id);
            self.click_inspect.clear();
            self.runtime.request_reschedule();
        }
        Ok(OverlayMutation {
            changed: true,
            topology_changed: has_active_lens,
            purge_sources: Vec::new(),
            prune_streams: Vec::new(),
        })
    }
}
