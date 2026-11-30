//! Cloud filtering, active/reference epoch scrubbing, comparison-mode
//! transitions, parent-owned style edits, `SceneClock` synchronization, and GPU
//! [`ScratchDemand`] calculations for [`TimelineLayerData`].

use veldmap_core::clock::{UtcDate, nearest_date_index};
use veldmap_core::tile::StreamKey;

use crate::clamp_unit_ratio;
use crate::colormap::ColormapId;
use crate::render::ScratchDemand;

use super::super::band_math::BandMathStyle;
use super::super::scene_content::SceneContent;
use super::super::style::normalize_stretch_range;
use super::TimelineLayerData;
use super::epoch::ReadyComparePair;
use super::types::TimelineCompareMode;

impl TimelineLayerData {
    pub(in crate::layers) fn filtered_indices(&self) -> Vec<usize> {
        let filtered: Vec<usize> = self
            .epochs
            .iter()
            .enumerate()
            .filter(|(_, e)| e.passes_cloud_filter(self.max_cloud_cover))
            .map(|(i, _)| i)
            .collect();
        if filtered.is_empty() && !self.epochs.is_empty() {
            // Never trap the user on an empty selection if all scenes exceed threshold.
            return (0..self.epochs.len()).collect();
        }
        filtered
    }

    pub(super) fn clamp_active_to_filter(&mut self) {
        let filtered = self.filtered_indices();
        if filtered.is_empty() {
            self.active_idx = 0;
            return;
        }
        if !filtered.contains(&self.active_idx) {
            let nearest = filtered
                .iter()
                .copied()
                .min_by_key(|&idx| idx.abs_diff(self.active_idx))
                .unwrap_or(filtered[0]);
            self.active_idx = nearest;
        }
    }

    /// Ensure any active comparison reference epoch (`ref_idx`) stays within
    /// `filtered_indices()` and strictly distinct from `active_idx`, falling
    /// back to `Single` when fewer than 2 filtered epochs remain.
    pub(super) fn clamp_compare_ref_to_filter(&mut self) {
        let Some(ref_idx) = self.compare.ref_idx() else {
            return;
        };
        let filtered = self.filtered_indices();
        if filtered.len() < 2 {
            self.compare = TimelineCompareMode::Single;
            return;
        }
        if filtered.contains(&ref_idx) && ref_idx != self.active_idx {
            return;
        }
        let replacement = filtered
            .iter()
            .copied()
            .filter(|&i| i != self.active_idx)
            .min_by_key(|&i| i.abs_diff(ref_idx))
            .unwrap_or_else(|| self.pick_default_ref_idx());
        if replacement == self.active_idx {
            self.compare = TimelineCompareMode::Single;
            return;
        }
        self.compare = self.compare.with_ref_idx(replacement);
    }

    /// Classify the active comparison pair `(ref_a, active_b)` when both epochs
    /// are ready and mutually compatible with `self.compare`.
    fn ready_compare_pair(&self) -> Option<ReadyComparePair<'_>> {
        let (active, ref_c) = self.active_and_ref_content()?;
        let bm_style = self.band_math_style.as_ref();
        match self.compare {
            TimelineCompareMode::Single => None,
            TimelineCompareMode::ScalarDiff { .. } => {
                if !ref_c.supports_scalar_diff(bm_style) || !active.supports_scalar_diff(bm_style) {
                    return None;
                }
                match (ref_c, active) {
                    (
                        SceneContent::BandSet { scl: scl_a, .. },
                        SceneContent::BandSet { scl: scl_b, .. },
                    ) => Some(ReadyComparePair::ScalarDiffBandSet {
                        scl_a: scl_a.as_deref(),
                        scl_b: scl_b.as_deref(),
                    }),
                    (SceneContent::Single(_), SceneContent::Single(_)) => {
                        Some(ReadyComparePair::ScalarDiffSingle)
                    }
                    _ => None,
                }
            }
            TimelineCompareMode::CrossFade { .. } => {
                if !ref_c.supports_cross_fade(bm_style) || !active.supports_cross_fade(bm_style) {
                    return None;
                }
                match (ref_c, active) {
                    (
                        SceneContent::BandSet { scl: scl_a, .. },
                        SceneContent::BandSet { scl: scl_b, .. },
                    ) => Some(ReadyComparePair::CrossFadeBandSet {
                        scl_a: scl_a.as_deref(),
                        scl_b: scl_b.as_deref(),
                    }),
                    (SceneContent::Single(_), SceneContent::Single(_)) => {
                        Some(ReadyComparePair::CrossFadeSingle)
                    }
                    _ => None,
                }
            }
            // Intra-layer EpochSwipe reuses the same scratch pool across halves
            // (`0` extra VRAM), handled directly in `scratch_requirements()`.
            TimelineCompareMode::EpochSwipe { .. } => None,
        }
    }

    pub(in crate::layers) fn is_scalar_diff_ready(&self) -> bool {
        matches!(
            self.ready_compare_pair(),
            Some(ReadyComparePair::ScalarDiffBandSet { .. } | ReadyComparePair::ScalarDiffSingle)
        )
    }

    pub(in crate::layers) fn scratch_requirements(&self) -> ScratchDemand {
        let Some(active) = self.active_ready_content() else {
            return ScratchDemand::NONE;
        };
        let bm_style = self.band_math_style.as_ref();
        match self.ready_compare_pair() {
            Some(ReadyComparePair::ScalarDiffBandSet { scl_a, scl_b }) => {
                let n = bm_style
                    .map_or(2, |s| s.formula().required_bands())
                    .clamp(1, 3);
                ScratchDemand {
                    float_bands: (n + 1).min(4),
                    needs_u8_mask: self.scl_mask_enabled() && (scl_a.is_some() || scl_b.is_some()),
                    rgba_targets: 0,
                }
            }
            Some(ReadyComparePair::ScalarDiffSingle) => ScratchDemand {
                float_bands: 2,
                needs_u8_mask: false,
                rgba_targets: 0,
            },
            Some(ReadyComparePair::CrossFadeBandSet { scl_a, scl_b }) => ScratchDemand {
                float_bands: 3,
                needs_u8_mask: self.scl_mask_enabled() && (scl_a.is_some() || scl_b.is_some()),
                rgba_targets: 1,
            },
            Some(ReadyComparePair::CrossFadeSingle) => ScratchDemand {
                float_bands: 0,
                needs_u8_mask: false,
                rgba_targets: 2,
            },
            None => {
                let active_req = active.scratch_requirements(bm_style);
                if matches!(self.compare, TimelineCompareMode::EpochSwipe { .. })
                    && let Some(ref_c) = self.ref_ready_content()
                {
                    active_req.merge(ref_c.scratch_requirements(bm_style))
                } else {
                    active_req
                }
            }
        }
    }

    /// Apply a shared `BandMathStyle` edit owned once on the timeline layer,
    /// clearing wanted `SCL` streams across ready epochs if cloud masking was
    /// toggled off. Returns `(changed, disabled_scl_streams)`.
    pub(in crate::layers) fn apply_band_math_style_edit(
        &mut self,
        edit: impl FnOnce(&mut BandMathStyle) -> bool,
    ) -> (bool, Vec<StreamKey>) {
        let Some(style) = self.band_math_style.as_mut() else {
            return (false, Vec::new());
        };
        let was_enabled = style.scl_mask_enabled();
        if !edit(style) {
            return (false, Vec::new());
        }
        let now_enabled = style.scl_mask_enabled();
        let mut disabled_scl = Vec::new();
        if was_enabled && !now_enabled {
            for content in self.slots.ready_values_mut() {
                if let Some(sk) = content.disable_scl_wanted() {
                    disabled_scl.push(sk);
                }
            }
        }
        (true, disabled_scl)
    }

    pub(super) fn supports_scalar_diff(&self) -> bool {
        if let Some(content) = self.any_ready_content() {
            return content.supports_scalar_diff(self.band_math_style.as_ref());
        }
        self.band_math_style
            .as_ref()
            .is_some_and(|s| s.formula().is_scalar())
    }

    pub(super) fn supports_cross_fade(&self) -> bool {
        if let Some(content) = self.any_ready_content() {
            return content.supports_cross_fade(self.band_math_style.as_ref());
        }
        self.band_math_style
            .as_ref()
            .is_none_or(|s| !s.formula().is_scalar())
    }

    fn pick_default_ref_idx(&self) -> usize {
        let filtered = self.filtered_indices();
        if let Some(pos) = filtered.iter().position(|&i| i == self.active_idx) {
            if pos > 0 {
                return filtered[pos - 1];
            }
            if pos + 1 < filtered.len() {
                return filtered[pos + 1];
            }
        }
        if self.active_idx > 0 {
            self.active_idx - 1
        } else {
            1.min(self.epochs.len().saturating_sub(1))
        }
    }

    pub(in crate::layers) fn set_active_epoch(&mut self, idx: usize) -> bool {
        if idx >= self.epochs.len() || idx == self.active_idx {
            return false;
        }
        let prev_active = self.active_idx;
        self.active_idx = idx;
        // Preserve `active_idx != ref_idx` when scrubbing onto the current
        // reference epoch by swapping `ref_idx` to the previous active epoch.
        if self.compare.ref_idx() == Some(idx) {
            self.compare = self.compare.with_ref_idx(prev_active);
        }
        // Allow explicit scrub-to-epoch to retry a previously failed epoch.
        let _ = self.retry_epoch(idx);
        self.touch_needed_ready();
        true
    }

    /// Synchronize `active_idx` to the filtered ISO-dated epoch nearest to
    /// `target` (used by global [`veldmap_core::clock::SceneClock`] scrubbing).
    pub(in crate::layers) fn sync_to_scene_date(&mut self, target: UtcDate) -> bool {
        let filtered = self.filtered_indices();
        if filtered.is_empty() {
            return false;
        }
        let dates: Vec<Option<UtcDate>> = filtered
            .iter()
            .map(|&idx| {
                self.epochs
                    .get(idx)
                    .and_then(|ep| UtcDate::parse_iso(ep.date_label()))
            })
            .collect();
        let Some(pos) = nearest_date_index(target, &dates) else {
            return false;
        };
        self.set_active_epoch(filtered[pos])
    }

    pub(in crate::layers) fn retry_epoch(&mut self, idx: usize) -> bool {
        self.slots.clear_failed_key(&idx)
    }

    /// Reset all failed epochs back to `Unloaded` (used when returning online
    /// after Offline Mode failed or deferred remote epoch opens).
    pub(in crate::layers) fn retry_all_failed(&mut self) -> bool {
        self.slots.clear_failed() > 0
    }

    /// Apply a single-raster style mutation to the timeline's parent-owned
    /// `LayerStyle` and propagate decode-time `NodataOverride` across ready
    /// `Single` epoch assets. Returns `(changed, superseded_streams)`.
    pub(in crate::layers) fn apply_single_raster_edit(
        &mut self,
        edit: super::super::manager::SingleRasterEdit,
    ) -> (
        bool,
        Vec<(
            veldmap_core::tile::SourceId,
            veldmap_core::tile::TileStreamSpec,
        )>,
    ) {
        if self.band_math_style.is_some() {
            return (false, Vec::new());
        }
        let mut changed = false;
        let mut superseded = Vec::new();
        if let super::super::manager::SingleRasterEdit::SetNodataOverride(nodata) = edit {
            let sanitized = nodata.sanitized();
            for content in self.slots.ready_values_mut() {
                if let SceneContent::Single(asset) = content {
                    match asset.set_nodata_override(sanitized) {
                        Ok(Some(old)) => {
                            superseded.push(old);
                            changed = true;
                        }
                        Ok(None) => {}
                        Err(err) => {
                            tracing::warn!(
                                error = %err,
                                "Failed to apply NoData override to timeline epoch asset"
                            );
                        }
                    }
                }
            }
            if let Some(style) = self.single_layer_style.as_mut() {
                let style_changed = style.set_nodata_override(sanitized);
                if style_changed || changed {
                    self.loading_stats_target = None;
                    style.scientific_mut().reset_stats();
                    changed = true;
                }
            } else {
                let cur = self
                    .single_style
                    .as_ref()
                    .map_or(veldmap_core::tile::NodataOverride::Source, |s| {
                        s.nodata_override
                    });
                if cur != sanitized {
                    let mut spec = self.single_style.clone().unwrap_or_default();
                    spec.nodata_override = sanitized;
                    self.single_style = Some(spec);
                    changed = true;
                }
            }
        } else if let Some(style) = self.single_layer_style.as_mut() {
            changed = style.apply_edit(edit);
        }

        if changed
            && let (Some(SceneContent::Single(asset)), Some(style)) =
                (self.any_ready_content(), self.single_layer_style.as_ref())
        {
            self.single_style = style.saved_style(asset.source().as_ref(), asset.meta().spec);
        }
        (changed, superseded)
    }

    pub(in crate::layers) fn step_epoch(&mut self, delta: i32) -> bool {
        let filtered = self.filtered_indices();
        if filtered.len() < 2 || delta == 0 {
            return false;
        }
        let cur_pos = filtered
            .iter()
            .position(|&i| i == self.active_idx)
            .unwrap_or(0);
        let target_pos = if delta > 0 {
            cur_pos
                .saturating_add(delta as usize)
                .min(filtered.len() - 1)
        } else {
            cur_pos.saturating_sub(delta.unsigned_abs() as usize)
        };
        self.set_active_epoch(filtered[target_pos])
    }

    pub(in crate::layers) fn set_cloud_filter(&mut self, max_cloud_cover: Option<f32>) -> bool {
        let next = max_cloud_cover
            .filter(|v| v.is_finite())
            .map(|v| v.clamp(0.0, 100.0));
        if self.max_cloud_cover == next {
            return false;
        }
        self.max_cloud_cover = next;
        self.clamp_active_to_filter();
        self.clamp_compare_ref_to_filter();
        self.touch_needed_ready();
        true
    }

    pub(in crate::layers) fn set_compare_mode(&mut self, mode: TimelineCompareMode) -> bool {
        let len = self.epochs.len();
        let normalized = match mode {
            TimelineCompareMode::Single => TimelineCompareMode::Single,
            TimelineCompareMode::ScalarDiff { ref_idx } => {
                if !self.supports_scalar_diff() || len < 2 {
                    return false;
                }
                let r = if ref_idx < len && ref_idx != self.active_idx {
                    ref_idx
                } else {
                    self.pick_default_ref_idx()
                };
                TimelineCompareMode::ScalarDiff { ref_idx: r }
            }
            TimelineCompareMode::CrossFade { ref_idx, blend_t } => {
                if !self.supports_cross_fade() || len < 2 {
                    return false;
                }
                let r = if ref_idx < len && ref_idx != self.active_idx {
                    ref_idx
                } else {
                    self.pick_default_ref_idx()
                };
                TimelineCompareMode::CrossFade {
                    ref_idx: r,
                    blend_t: clamp_unit_ratio(blend_t),
                }
            }
            TimelineCompareMode::EpochSwipe { ref_idx } => {
                if len < 2 {
                    return false;
                }
                let r = if ref_idx < len && ref_idx != self.active_idx {
                    ref_idx
                } else {
                    self.pick_default_ref_idx()
                };
                TimelineCompareMode::EpochSwipe { ref_idx: r }
            }
        };
        if self.compare == normalized {
            return false;
        }
        self.compare = normalized;
        if let Some(r) = self.compare.ref_idx() {
            let _ = self.retry_epoch(r);
        }
        self.touch_needed_ready();
        true
    }

    pub(in crate::layers) fn set_blend_t(&mut self, blend_t: f32) -> bool {
        let TimelineCompareMode::CrossFade {
            ref_idx,
            blend_t: cur,
        } = self.compare
        else {
            return false;
        };
        let next = if blend_t.is_finite() {
            blend_t.clamp(0.0, 1.0)
        } else {
            cur
        };
        if (cur - next).abs() <= f32::EPSILON {
            return false;
        }
        self.compare = TimelineCompareMode::CrossFade {
            ref_idx,
            blend_t: next,
        };
        true
    }

    pub(in crate::layers) fn set_diff_stretch_range(&mut self, min: f64, max: f64) -> bool {
        let Some((lo, hi)) =
            normalize_stretch_range(self.diff_stretch_min, self.diff_stretch_max, min, max)
        else {
            return false;
        };
        self.diff_stretch_min = lo;
        self.diff_stretch_max = hi;
        true
    }

    pub(in crate::layers) fn set_diff_colormap(
        &mut self,
        colormap: ColormapId,
        invert: bool,
    ) -> bool {
        if self.diff_colormap == colormap && self.diff_invert_colormap == invert {
            return false;
        }
        self.diff_colormap = colormap;
        self.diff_invert_colormap = invert;
        true
    }
}
