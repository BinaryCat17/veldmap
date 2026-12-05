//! Contextual floating Timeline action dispatch for [`VeldmapApp`].

use veldmap_core::clock::{SceneEpochComparison, SceneTemporalMode, UtcDate};

use crate::layers::{
    BandMathEdit, CatalogMosaicCompareMode, CatalogMosaicEdit, LayerId, LayerSummary,
    LayerSummaryKind, OverlayEdit, TimelineCompareMode, TimelineEdit, TimelineSummary,
    find_primary_temporal_layer,
};
use crate::scene::SceneState;
use crate::ui::hud::CompareDatesChoice;
use crate::ui::timeline::{
    CompareStepBound, TimelineAction, TimelineSourceKind, archive_bounds_for_context,
    clamp_step_epoch_a_days, project_timeline_context, resolve_step_acquisition_with_bound,
};

use super::super::VeldmapApp;
use super::super::tools::exit_all_temporal_comparisons;

/// Resolve the default pre-event `Epoch A` date for `ToggleCompare`, returning
/// `None` when no temporal layer (`CatalogMosaic` or `Timeline`) is loaded so
/// `scene_clock.comparison()` is never pinned without a temporal layer.
///
/// For `CatalogMosaic` in `CloudFreeComposite { window_days }`, anchors from
/// `winning_center_date` (when present and `<= date_b`) and requires a gap of
/// at least `window_days` (preferring eligible clear passes first) so Epoch A's
/// trailing composite window selects a distinct scene from Epoch B instead of
/// opening with identical Left and Right imagery.
fn resolve_toggle_compare_epoch_a(
    summaries: &[LayerSummary],
    date_b: UtcDate,
    mode: SceneTemporalMode,
) -> Option<UtcDate> {
    let primary = find_primary_temporal_layer(summaries)?;
    let (anchor, min_gap, prior_tick) = match &primary.kind {
        LayerSummaryKind::CatalogMosaic(cm) => {
            let is_cloud_free = matches!(mode, SceneTemporalMode::CloudFreeComposite { .. });
            let min_gap = match mode {
                SceneTemporalMode::CloudFreeComposite { window_days } => {
                    i64::from(window_days.max(1))
                }
                SceneTemporalMode::SinglePass => 5,
            };
            let anchor = match mode {
                SceneTemporalMode::CloudFreeComposite { .. } => cm
                    .winning_center_date
                    .filter(|&w| w <= date_b)
                    .unwrap_or(date_b),
                SceneTemporalMode::SinglePass => date_b,
            };
            let in_baseline_window = |d: UtcDate| {
                let gap = anchor.days_since(d);
                (min_gap..=120).contains(&gap)
            };
            let distinct_prior = |d: UtcDate| anchor.days_since(d) >= min_gap;
            let pick = cm
                .discovered_ticks
                .iter()
                .rev()
                .find(|t| t.eligible && in_baseline_window(t.date))
                .or_else(|| {
                    cm.discovered_ticks
                        .iter()
                        .rev()
                        .find(|t| t.eligible && distinct_prior(t.date))
                })
                .or_else(|| {
                    if is_cloud_free {
                        cm.discovered_ticks
                            .iter()
                            .rev()
                            .find(|t| t.eligible && t.date < anchor)
                    } else {
                        cm.discovered_ticks
                            .iter()
                            .rev()
                            .find(|t| in_baseline_window(t.date))
                            .or_else(|| {
                                cm.discovered_ticks
                                    .iter()
                                    .rev()
                                    .find(|t| distinct_prior(t.date))
                            })
                            .or_else(|| {
                                cm.discovered_ticks
                                    .iter()
                                    .rev()
                                    .find(|t| t.eligible && t.date < anchor)
                            })
                            .or_else(|| cm.discovered_ticks.iter().rev().find(|t| t.date < anchor))
                    }
                })
                .map(|t| t.date);
            (anchor, min_gap, pick)
        }
        LayerSummaryKind::Timeline(tl) => {
            let pick = tl
                .active_idx
                .checked_sub(1)
                .and_then(|idx| tl.epochs.get(idx))
                .and_then(|ep| UtcDate::parse_iso(&ep.date_label));
            (date_b, 5, pick)
        }
        _ => (date_b, 5, None),
    };
    Some(prior_tick.unwrap_or_else(|| anchor.add_days(-min_gap.max(30))))
}

/// Pin `scene_clock.comparison()` on `scene` only when a temporal layer exists.
fn try_pin_compare_on_scene(scene: &mut SceneState) -> bool {
    let clock = scene.scene_clock();
    let date_b = clock.active_date();
    let mode = clock.mode();
    let summaries = scene.overlays().layer_summaries_arc();
    let Some(date_a) = resolve_toggle_compare_epoch_a(&summaries, date_b, mode) else {
        return false;
    };
    scene.pin_scene_clock_comparison(date_a, date_b)
}

/// Suspend active `Dates` A/B comparison into `suspended` and clear temporal
/// layer comparison modes while switching the Compare Bar to `Layers` mode.
pub(super) fn suspend_compare_dates(
    scene: &mut SceneState,
    suspended: &mut Option<SceneEpochComparison>,
) {
    if let Some(cmp) = scene.scene_clock().comparison() {
        *suspended = Some(cmp);
    }
    let _ = exit_all_temporal_comparisons(scene);
}

/// Ensure `scene_clock.comparison()` is pinned, restoring previously suspended
/// `Dates` A/B dates before falling back to [`try_pin_compare_on_scene`].
pub(super) fn restore_or_pin_compare_dates(
    scene: &mut SceneState,
    suspended: &mut Option<SceneEpochComparison>,
) -> bool {
    if scene.scene_clock().comparison().is_some() {
        return true;
    }
    if let Some(saved) = suspended.take() {
        let _ = scene.set_scene_clock_date(saved.epoch_b_date());
        let _ = scene.pin_scene_clock_comparison(saved.epoch_a_date(), saved.epoch_b_date());
        if scene.scene_clock().comparison().is_some() {
            return true;
        }
    }
    try_pin_compare_on_scene(scene)
}

fn nearest_timeline_epoch_idx(tl: &TimelineSummary, target: UtcDate) -> Option<usize> {
    let dates: Vec<Option<UtcDate>> = tl
        .epochs
        .iter()
        .map(|ep| UtcDate::parse_iso(&ep.date_label))
        .collect();
    veldmap_core::clock::nearest_date_index(target, &dates)
}

/// Reconcile [`veldmap_core::clock::SceneClock`] (`active_date` and
/// `comparison`) back from the primary `LocalTimeline`'s actual
/// `(ref_idx, active_idx)` epoch dates so the Timeline dock and rendered globe
/// never desync (for example when an explicit calendar pick targets the same
/// epoch as the opposite compare handle and `TimelineLayerData` swaps or keeps
/// a distinct `ref_idx`).
fn reconcile_clock_comparison_with_local_timeline(scene: &mut SceneState) -> bool {
    let Some(cmp) = scene.scene_clock().comparison() else {
        return false;
    };
    let summaries = scene.overlays().layer_summaries_arc();
    let Some(primary) = find_primary_temporal_layer(&summaries) else {
        return false;
    };
    let LayerSummaryKind::Timeline(tl) = &primary.kind else {
        return false;
    };
    let Some(ref_idx) = tl.compare.ref_idx() else {
        return false;
    };
    let Some(actual_a) = tl
        .epochs
        .get(ref_idx)
        .and_then(|ep| UtcDate::parse_iso(&ep.date_label))
    else {
        return false;
    };
    let Some(actual_b) = tl
        .epochs
        .get(tl.active_idx)
        .and_then(|ep| UtcDate::parse_iso(&ep.date_label))
    else {
        return false;
    };
    let mut reconciled = false;
    if scene.scene_clock().active_date() != actual_b {
        reconciled |= scene.set_scene_clock_date(actual_b);
    }
    if (cmp.epoch_a_date(), cmp.epoch_b_date()) != (actual_a, actual_b) {
        reconciled |= scene.pin_scene_clock_comparison(actual_a, actual_b);
    }
    reconciled
}

fn apply_ribbon_active_date_on_scene(scene: &mut SceneState, target: UtcDate) -> bool {
    let prev_active = scene.scene_clock().active_date();
    let prev_cmp = scene.scene_clock().comparison();
    let mut changed = scene.set_scene_clock_date(target);
    if let Some(cmp) = scene.scene_clock().comparison()
        && cmp.epoch_b_date() != target
    {
        changed |= scene.pin_scene_clock_comparison(cmp.epoch_a_date(), target);
    }
    let _ = reconcile_clock_comparison_with_local_timeline(scene);
    changed
        || scene.scene_clock().active_date() != prev_active
        || scene.scene_clock().comparison() != prev_cmp
}

fn apply_ribbon_epoch_a_on_scene(scene: &mut SceneState, next_a: UtcDate) -> bool {
    let Some(prev_cmp) = scene.scene_clock().comparison() else {
        return false;
    };
    if !scene.pin_scene_clock_comparison(next_a, prev_cmp.epoch_b_date()) {
        return false;
    }
    let mut layer_changed = false;
    let summaries = scene.overlays().layer_summaries_arc();
    if let Some(primary) = find_primary_temporal_layer(&summaries)
        && let LayerSummaryKind::Timeline(tl) = &primary.kind
        && let Some(next_ref) = nearest_timeline_epoch_idx(tl, next_a)
    {
        let next_mode = match tl.compare {
            TimelineCompareMode::Single => None,
            TimelineCompareMode::EpochSwipe { .. } => {
                Some(TimelineCompareMode::EpochSwipe { ref_idx: next_ref })
            }
            TimelineCompareMode::ScalarDiff { .. } => {
                Some(TimelineCompareMode::ScalarDiff { ref_idx: next_ref })
            }
            TimelineCompareMode::CrossFade { blend_t, .. } => {
                Some(TimelineCompareMode::CrossFade {
                    ref_idx: next_ref,
                    blend_t,
                })
            }
        };
        if let Some(mode) = next_mode {
            layer_changed = scene.edit_overlay(
                primary.id,
                OverlayEdit::Timeline(TimelineEdit::SetCompareMode(mode)),
            );
        }
    }
    let _ = reconcile_clock_comparison_with_local_timeline(scene);
    layer_changed || scene.scene_clock().comparison() != Some(prev_cmp)
}

impl VeldmapApp {
    /// Pin (or restore suspended) `scene_clock.comparison()` and activate
    /// intra-layer `Dates` Epoch Swipe on `layer_id`.
    pub(in crate::app) fn activate_temporal_epoch_swipe(&mut self, layer_id: LayerId) -> bool {
        if !restore_or_pin_compare_dates(&mut self.scene, &mut self.suspended_compare_dates) {
            return false;
        }
        let summaries = self.scene.overlays().layer_summaries_arc();
        let Some(target) = summaries.iter().find(|s| s.id == layer_id) else {
            return false;
        };
        match &target.kind {
            LayerSummaryKind::CatalogMosaic(_) => {
                let _ = self.scene.edit_overlay(
                    layer_id,
                    OverlayEdit::CatalogMosaic(CatalogMosaicEdit::SetCompareMode(
                        CatalogMosaicCompareMode::EpochSwipe,
                    )),
                );
                self.activate_intra_layer_swipe(layer_id);
                self.scene_clock_user_set = true;
                true
            }
            LayerSummaryKind::Timeline(tl) => {
                let ref_idx = self
                    .scene
                    .scene_clock()
                    .comparison()
                    .and_then(|cmp| nearest_timeline_epoch_idx(tl, cmp.epoch_a_date()))
                    .or_else(|| tl.compare.ref_idx())
                    .or_else(|| tl.active_idx.checked_sub(1))
                    .or_else(|| (tl.epochs.len() > 1).then_some(0));
                let Some(ref_idx) = ref_idx else {
                    return false;
                };
                let _ = self.scene.edit_overlay(
                    layer_id,
                    OverlayEdit::Timeline(TimelineEdit::SetCompareMode(
                        TimelineCompareMode::EpochSwipe { ref_idx },
                    )),
                );
                let _ = reconcile_clock_comparison_with_local_timeline(&mut self.scene);
                self.activate_intra_layer_swipe(layer_id);
                self.scene_clock_user_set = true;
                true
            }
            _ => false,
        }
    }

    /// Switch `layer_id` between `Dates` sub-modes (`Swipe`, `Fade`, `Δ Diff`)
    /// on the unified Top-Center Compare Bar while preserving pinned A/B dates.
    pub(in crate::app) fn set_dates_compare_mode(
        &mut self,
        layer_id: LayerId,
        choice: CompareDatesChoice,
    ) -> bool {
        if choice == CompareDatesChoice::Swipe {
            return self.activate_temporal_epoch_swipe(layer_id);
        }
        if !restore_or_pin_compare_dates(&mut self.scene, &mut self.suspended_compare_dates) {
            return false;
        }
        let summaries = self.scene.overlays().layer_summaries_arc();
        let Some(target) = summaries.iter().find(|s| s.id == layer_id) else {
            return false;
        };
        match &target.kind {
            LayerSummaryKind::CatalogMosaic(_) => {
                let mode = match choice {
                    CompareDatesChoice::Swipe => CatalogMosaicCompareMode::EpochSwipe,
                    CompareDatesChoice::Fade => {
                        CatalogMosaicCompareMode::CrossFade { blend_t: 0.5 }
                    }
                    CompareDatesChoice::ScalarDiff => CatalogMosaicCompareMode::ScalarDiff,
                };
                let _ = self.scene.edit_overlay(
                    layer_id,
                    OverlayEdit::CatalogMosaic(CatalogMosaicEdit::SetCompareMode(mode)),
                );
                let _ = self
                    .scene
                    .edit_overlay(layer_id, OverlayEdit::SetVisible(true));
                self.deactivate_swipe_curtain_preserving_dates();
                self.scene_clock_user_set = true;
                true
            }
            LayerSummaryKind::Timeline(tl) => {
                let ref_idx = self
                    .scene
                    .scene_clock()
                    .comparison()
                    .and_then(|cmp| nearest_timeline_epoch_idx(tl, cmp.epoch_a_date()))
                    .or_else(|| tl.compare.ref_idx())
                    .or_else(|| tl.active_idx.checked_sub(1))
                    .or_else(|| (tl.epochs.len() > 1).then_some(0));
                let Some(r) = ref_idx else {
                    return false;
                };
                let mode = match choice {
                    CompareDatesChoice::Swipe => TimelineCompareMode::EpochSwipe { ref_idx: r },
                    CompareDatesChoice::Fade => TimelineCompareMode::CrossFade {
                        ref_idx: r,
                        blend_t: 0.5,
                    },
                    CompareDatesChoice::ScalarDiff => {
                        TimelineCompareMode::ScalarDiff { ref_idx: r }
                    }
                };
                let _ = self.scene.edit_overlay(
                    layer_id,
                    OverlayEdit::Timeline(TimelineEdit::SetCompareMode(mode)),
                );
                let _ = reconcile_clock_comparison_with_local_timeline(&mut self.scene);
                let _ = self
                    .scene
                    .edit_overlay(layer_id, OverlayEdit::SetVisible(true));
                self.deactivate_swipe_curtain_preserving_dates();
                self.scene_clock_user_set = true;
                true
            }
            _ => false,
        }
    }

    pub(in crate::app) fn apply_ribbon_active_date(&mut self, target: UtcDate) -> bool {
        let changed = apply_ribbon_active_date_on_scene(&mut self.scene, target);
        if changed {
            self.scene_clock_user_set = true;
        }
        changed
    }

    fn apply_ribbon_epoch_a(&mut self, next_a: UtcDate) -> bool {
        let changed = apply_ribbon_epoch_a_on_scene(&mut self.scene, next_a);
        if changed {
            self.scene_clock_user_set = true;
        }
        changed
    }

    pub(in crate::app) fn apply_timeline_actions(&mut self, actions: Vec<TimelineAction>) -> bool {
        let mut needs_repaint = false;
        let mut session_dirty = false;
        for action in actions {
            match action {
                TimelineAction::SetDate(date) => {
                    if self.apply_ribbon_active_date(date) {
                        session_dirty = true;
                        needs_repaint = true;
                    }
                }
                TimelineAction::SetEpochA(date) => {
                    if self.apply_ribbon_epoch_a(date) {
                        session_dirty = true;
                        needs_repaint = true;
                    }
                }
                TimelineAction::StepAcquisition(direction) => {
                    let summaries = self.scene.overlays().layer_summaries_arc();
                    let context = project_timeline_context(&summaries);
                    let clock = self.scene.scene_clock();
                    let current = clock.active_date();
                    let today = UtcDate::today_utc();
                    let archive_bounds = archive_bounds_for_context(&context, current, today);
                    let is_catalog = context.source_kind == TimelineSourceKind::CatalogMosaic;
                    let effective_mode = if is_catalog {
                        clock.mode()
                    } else {
                        SceneTemporalMode::SinglePass
                    };
                    let step_winning = if is_catalog {
                        context.winning_center_date
                    } else {
                        None
                    };
                    let compare_bound = clock
                        .comparison()
                        .map(|cmp| CompareStepBound::StrictAfter(cmp.epoch_a_date()));
                    if let Some(next) = resolve_step_acquisition_with_bound(
                        context.source_kind,
                        effective_mode,
                        current,
                        step_winning,
                        &context.ticks,
                        archive_bounds,
                        context.too_coarse,
                        direction,
                        false,
                        compare_bound,
                    ) && self.apply_ribbon_active_date(next)
                    {
                        session_dirty = true;
                        needs_repaint = true;
                    }
                }
                TimelineAction::SetMode(mode) => {
                    if self.scene.set_scene_clock_mode(mode) {
                        self.scene_clock_user_set = true;
                        session_dirty = true;
                        needs_repaint = true;
                    }
                }
                TimelineAction::ToggleCompare => {
                    if self.scene.scene_clock().comparison().is_some() {
                        let _ = self.exit_compare_mode();
                        needs_repaint = true;
                    } else {
                        let primary_id = {
                            let summaries = self.scene.overlays().layer_summaries_arc();
                            find_primary_temporal_layer(&summaries).map(|l| l.id)
                        };
                        if let Some(id) = primary_id
                            && self.activate_temporal_epoch_swipe(id)
                        {
                            session_dirty = true;
                            needs_repaint = true;
                        } else {
                            self.set_status_notice(
                                "Load a temporal layer (Sentinel-2 Live Mosaic or dated folder) to compare epochs."
                                    .to_owned(),
                            );
                            needs_repaint = true;
                        }
                    }
                }
                TimelineAction::StepEpochADays(delta) => {
                    if let Some(cmp) = self.scene.scene_clock().comparison() {
                        let summaries = self.scene.overlays().layer_summaries_arc();
                        let context = project_timeline_context(&summaries);
                        let today = UtcDate::today_utc();
                        let archive_bounds = archive_bounds_for_context(
                            &context,
                            self.scene.scene_clock().active_date(),
                            today,
                        );
                        if let Some(next_a) = clamp_step_epoch_a_days(
                            cmp.epoch_a_date(),
                            cmp.epoch_b_date(),
                            delta,
                            archive_bounds,
                        ) && self.apply_ribbon_epoch_a(next_a)
                        {
                            session_dirty = true;
                            needs_repaint = true;
                        }
                    }
                }
                TimelineAction::StepEpochAAcquisition(direction) => {
                    if let Some(cmp) = self.scene.scene_clock().comparison() {
                        let summaries = self.scene.overlays().layer_summaries_arc();
                        let context = project_timeline_context(&summaries);
                        let today = UtcDate::today_utc();
                        let archive_bounds =
                            archive_bounds_for_context(&context, cmp.epoch_a_date(), today);
                        if let Some(next_a) = resolve_step_acquisition_with_bound(
                            context.source_kind,
                            SceneTemporalMode::SinglePass,
                            cmp.epoch_a_date(),
                            None,
                            &context.ticks,
                            archive_bounds,
                            context.too_coarse,
                            direction,
                            false,
                            Some(CompareStepBound::StrictBefore(cmp.epoch_b_date())),
                        ) && self.apply_ribbon_epoch_a(next_a)
                        {
                            session_dirty = true;
                            needs_repaint = true;
                        }
                    }
                }
                TimelineAction::SetMaxCloudCover {
                    layer_id,
                    is_catalog,
                    max_cloud_cover,
                    commit,
                } => {
                    let edit = if is_catalog {
                        OverlayEdit::CatalogMosaic(CatalogMosaicEdit::SetMaxCloudCover(
                            max_cloud_cover,
                        ))
                    } else {
                        OverlayEdit::Timeline(TimelineEdit::SetCloudFilter(Some(max_cloud_cover)))
                    };
                    let changed = self.scene.edit_overlay(layer_id, edit);
                    needs_repaint |= changed;
                    if commit {
                        session_dirty = true;
                    }
                }
                TimelineAction::SetQaMaskEnabled {
                    layer_id,
                    is_catalog,
                    enabled,
                } => {
                    let bm = BandMathEdit::SetQaMaskEnabled(enabled);
                    let edit = if is_catalog {
                        OverlayEdit::CatalogMosaic(CatalogMosaicEdit::BandMath(bm))
                    } else {
                        OverlayEdit::Timeline(TimelineEdit::BandMath(bm))
                    };
                    if self.scene.edit_overlay(layer_id, edit) {
                        session_dirty = true;
                        needs_repaint = true;
                    }
                }
                TimelineAction::SetQaMaskBits {
                    layer_id,
                    is_catalog,
                    mask_bits,
                } => {
                    let bm = BandMathEdit::SetQaMaskBits(mask_bits);
                    let edit = if is_catalog {
                        OverlayEdit::CatalogMosaic(CatalogMosaicEdit::BandMath(bm))
                    } else {
                        OverlayEdit::Timeline(TimelineEdit::BandMath(bm))
                    };
                    if self.scene.edit_overlay(layer_id, edit) {
                        session_dirty = true;
                        needs_repaint = true;
                    }
                }
                TimelineAction::SetQaDilationPx {
                    layer_id,
                    is_catalog,
                    dilation_px,
                } => {
                    let bm = BandMathEdit::SetQaDilationPx(dilation_px);
                    let edit = if is_catalog {
                        OverlayEdit::CatalogMosaic(CatalogMosaicEdit::BandMath(bm))
                    } else {
                        OverlayEdit::Timeline(TimelineEdit::BandMath(bm))
                    };
                    if self.scene.edit_overlay(layer_id, edit) {
                        session_dirty = true;
                        needs_repaint = true;
                    }
                }
                TimelineAction::ZoomToStreamingAltitude(layer_id) => {
                    self.zoom_in_to_streaming_altitude(Some(layer_id));
                    needs_repaint = true;
                }
            }
        }
        if session_dirty {
            self.persist_session_snapshot(&[]);
        }
        needs_repaint
    }
}

#[cfg(test)]
mod timeline_action_tests {
    use std::sync::Arc;

    use veldmap_core::budget::MemoryBudget;
    use veldmap_core::clock::UtcDate;
    use veldmap_core::sync::Wakeup;
    use veldmap_storage::StoragePaths;
    use veldmap_storage::test_support::TestTempDir;

    use crate::layers::{
        BandMathEdit, CatalogMosaicEdit, CatalogMosaicLens, CatalogMosaicOpenRequest,
        DiscoveredTick, LayerSummaryKind, OverlayEdit, TimelineCompareMode,
        TimelineEpochSourceSpec, TimelineEpochSpec, TimelineOpenRequest,
    };
    use crate::scene::{OfflinePolicy, SceneState};
    use crate::storage::AppStorage;
    use crate::ui::timeline::{
        CompareStepBound, GIBS_VIIRS_ARCHIVE_MIN, SENTINEL2_ARCHIVE_MIN, TimelineSourceKind,
        clamp_step_epoch_a_days, project_timeline_context, resolve_step_acquisition,
        resolve_step_acquisition_with_bound,
    };

    use super::{
        apply_ribbon_active_date_on_scene, apply_ribbon_epoch_a_on_scene,
        restore_or_pin_compare_dates, suspend_compare_dates, try_pin_compare_on_scene,
    };

    #[test]
    fn toggle_compare_guard_refuses_to_pin_when_no_temporal_layer_loaded() {
        let dir = TestTempDir::new("timeline-toggle-compare-guard");
        let paths = StoragePaths::with_root(dir.path());
        let wakeup: Wakeup = Arc::new(|| {});
        let mut storage = AppStorage::open(Arc::clone(&wakeup), Some(paths));
        let budget = MemoryBudget::default();
        let mut scene = SceneState::new(
            storage.settings().basemap_config(),
            None,
            storage.disk_cache(),
            storage.catalog_cache(),
            wakeup,
            &budget,
            OfflinePolicy::AirGapped,
        )
        .expect("scene init");

        // 1. With zero temporal layers, ToggleCompare must NOT pin scene_clock.comparison().
        assert!(
            !try_pin_compare_on_scene(&mut scene),
            "ToggleCompare must be a no-op without a temporal layer"
        );
        assert_eq!(scene.scene_clock().comparison(), None);

        // 2. Once a CatalogMosaic temporal layer is loaded, ToggleCompare pins comparison cleanly.
        let _ = scene
            .open_catalog_mosaic(CatalogMosaicOpenRequest {
                lens: CatalogMosaicLens::analytical("ndvi"),
                ..CatalogMosaicOpenRequest::default()
            })
            .expect("open catalog mosaic");
        assert!(try_pin_compare_on_scene(&mut scene));
        assert!(scene.scene_clock().comparison().is_some());

        scene.begin_shutdown();
        storage.begin_shutdown();
        scene.close_uploads();
        scene.finish_shutdown();
        storage.finish_shutdown();
    }

    #[test]
    fn zero_dead_click_step_skips_same_winning_pass_and_disables_at_bounds() {
        use veldmap_core::clock::SceneTemporalMode;

        let d1 = UtcDate::new(2026, 11, 18).expect("d1");
        let d2 = UtcDate::new(2026, 11, 23).expect("d2");
        let d_cloudy = UtcDate::new(2026, 11, 25).expect("d_cloudy");
        let d3 = UtcDate::new(2026, 11, 28).expect("d3");
        let active_after_latest = UtcDate::new(2026, 12, 2).expect("active");
        let today = UtcDate::new(2026, 12, 4).expect("today");
        let bounds = (SENTINEL2_ARCHIVE_MIN, today);
        let ticks = [
            DiscoveredTick::new(d1, Some(4.0), None, true),
            DiscoveredTick::new(d2, Some(12.0), None, true),
            DiscoveredTick::new(d_cloudy, Some(95.0), None, false),
            DiscoveredTick::new(d3, Some(0.0), Some(93.0), true),
        ];

        // 1. In CloudFreeComposite when active_date=Dec 02 but winning_center_date=Nov 28:
        //    Prev skips Nov 28 (already shown!) straight to Nov 23, and Next returns None
        //    (NEVER crawling onto empty Dec 03).
        let cf = SceneTemporalMode::cloud_free_composite(14);
        assert_eq!(
            resolve_step_acquisition(
                TimelineSourceKind::CatalogMosaic,
                cf,
                active_after_latest,
                Some(d3),
                &ticks,
                bounds,
                false,
                -1,
                false,
            ),
            Some(d2)
        );
        assert_eq!(
            resolve_step_acquisition(
                TimelineSourceKind::CatalogMosaic,
                cf,
                active_after_latest,
                Some(d3),
                &ticks,
                bounds,
                false,
                1,
                false,
            ),
            None
        );

        // 2. From d2, Next skips ineligible cloudy pass (Nov 25) straight to d3 (Nov 28).
        assert_eq!(
            resolve_step_acquisition(
                TimelineSourceKind::CatalogMosaic,
                cf,
                d2,
                Some(d2),
                &ticks,
                bounds,
                false,
                1,
                false,
            ),
            Some(d3)
        );

        // 3. SinglePass steps over eligible passes by default, or all passes when Shift is held.
        assert_eq!(
            resolve_step_acquisition(
                TimelineSourceKind::CatalogMosaic,
                SceneTemporalMode::SinglePass,
                d3,
                Some(d3),
                &ticks,
                bounds,
                false,
                -1,
                false,
            ),
            Some(d2)
        );
        assert_eq!(
            resolve_step_acquisition(
                TimelineSourceKind::CatalogMosaic,
                SceneTemporalMode::SinglePass,
                d3,
                Some(d3),
                &ticks,
                bounds,
                false,
                -1,
                true,
            ),
            Some(d_cloudy)
        );
        // Past earliest/latest discovered pass -> None (never empty calendar days).
        assert_eq!(
            resolve_step_acquisition(
                TimelineSourceKind::CatalogMosaic,
                SceneTemporalMode::SinglePass,
                d1,
                None,
                &ticks,
                bounds,
                false,
                -1,
                false,
            ),
            None
        );
        assert_eq!(
            resolve_step_acquisition(
                TimelineSourceKind::CatalogMosaic,
                SceneTemporalMode::SinglePass,
                d3,
                None,
                &ticks,
                bounds,
                false,
                1,
                false,
            ),
            None
        );
        // Orbital too_coarse with zero ticks -> disabled in both directions.
        assert_eq!(
            resolve_step_acquisition(
                TimelineSourceKind::CatalogMosaic,
                cf,
                d2,
                None,
                &[],
                bounds,
                true,
                -1,
                false,
            ),
            None
        );

        // 4. NASA GIBS VIIRS daily basemap steps ±1 day clamped inside archive bounds.
        let gibs_bounds = (GIBS_VIIRS_ARCHIVE_MIN, today);
        assert_eq!(
            resolve_step_acquisition(
                TimelineSourceKind::GibsViirsOnly,
                SceneTemporalMode::SinglePass,
                today,
                None,
                &[],
                gibs_bounds,
                false,
                1,
                false,
            ),
            None
        );
        assert_eq!(
            resolve_step_acquisition(
                TimelineSourceKind::GibsViirsOnly,
                SceneTemporalMode::SinglePass,
                today,
                None,
                &[],
                gibs_bounds,
                false,
                -1,
                false,
            ),
            Some(today.add_days(-1))
        );
    }

    #[test]
    fn switching_compare_dates_to_layers_and_back_preserves_chosen_dates() {
        let dir = TestTempDir::new("timeline-suspend-restore-dates");
        let paths = StoragePaths::with_root(dir.path());
        let wakeup: Wakeup = Arc::new(|| {});
        let mut storage = AppStorage::open(Arc::clone(&wakeup), Some(paths));
        let budget = MemoryBudget::default();
        let mut scene = SceneState::new(
            storage.settings().basemap_config(),
            None,
            storage.disk_cache(),
            storage.catalog_cache(),
            wakeup,
            &budget,
            OfflinePolicy::AirGapped,
        )
        .expect("scene init");

        let layer_id = scene
            .open_catalog_mosaic(CatalogMosaicOpenRequest {
                lens: CatalogMosaicLens::analytical("ndvi"),
                ..CatalogMosaicOpenRequest::default()
            })
            .expect("open catalog mosaic");

        let d_a = UtcDate::new(2023, 4, 10).expect("d_a");
        let d_b = UtcDate::new(2024, 8, 22).expect("d_b");
        assert!(scene.set_scene_clock_date(d_b));
        assert!(scene.pin_scene_clock_comparison(d_a, d_b));
        assert!(scene.edit_overlay(
            layer_id,
            crate::layers::OverlayEdit::CatalogMosaic(
                crate::layers::CatalogMosaicEdit::SetCompareMode(
                    crate::layers::CatalogMosaicCompareMode::EpochSwipe
                )
            ),
        ));

        let mut suspended = None;
        // Switching Dates -> Layers suspends A/B dates cleanly.
        suspend_compare_dates(&mut scene, &mut suspended);
        assert_eq!(scene.scene_clock().comparison(), None);
        assert_eq!(
            suspended.map(|c| (c.epoch_a_date(), c.epoch_b_date())),
            Some((d_a, d_b))
        );

        // Switching Layers -> Dates restores exact user-chosen A/B dates.
        assert!(restore_or_pin_compare_dates(&mut scene, &mut suspended));
        let restored = scene.scene_clock().comparison().expect("restored cmp");
        assert_eq!(restored.epoch_a_date(), d_a);
        assert_eq!(restored.epoch_b_date(), d_b);
        assert_eq!(scene.scene_clock().active_date(), d_b);
        assert!(suspended.is_none());

        scene.begin_shutdown();
        storage.begin_shutdown();
        scene.close_uploads();
        scene.finish_shutdown();
        storage.finish_shutdown();
    }

    #[test]
    fn toggle_compare_epoch_a_prefers_any_discovered_prior_tick_before_30d_fallback() {
        use veldmap_core::clock::SceneTemporalMode;

        use crate::layers::{DiscoveredTick, LayerSummaryKind};

        use super::resolve_toggle_compare_epoch_a;

        let dir = TestTempDir::new("timeline-toggle-compare-prior-tick");
        let paths = StoragePaths::with_root(dir.path());
        let wakeup: Wakeup = Arc::new(|| {});
        let mut storage = AppStorage::open(Arc::clone(&wakeup), Some(paths));
        let budget = MemoryBudget::default();
        let mut scene = SceneState::new(
            storage.settings().basemap_config(),
            None,
            storage.disk_cache(),
            storage.catalog_cache(),
            wakeup,
            &budget,
            OfflinePolicy::AirGapped,
        )
        .expect("scene init");

        let _ = scene
            .open_catalog_mosaic(CatalogMosaicOpenRequest {
                lens: CatalogMosaicLens::analytical("ndvi"),
                ..CatalogMosaicOpenRequest::default()
            })
            .expect("open catalog mosaic");

        let base_summary = scene.overlays().layer_summaries_arc()[0].clone();
        let with_ticks = |dates: &[UtcDate]| {
            let mut s = base_summary.clone();
            if let LayerSummaryKind::CatalogMosaic(ref mut cm) = s.kind {
                cm.discovered_ticks = dates
                    .iter()
                    .map(|&d| DiscoveredTick::new(d, Some(5.0), None, true))
                    .collect();
            }
            vec![s]
        };

        let date_b = UtcDate::new(2025, 7, 15).expect("date_b");
        let tick_old = UtcDate::new(2025, 1, 10).expect("tick_old");
        let tick_mid = UtcDate::new(2025, 6, 25).expect("tick_mid");
        let tick_near = UtcDate::new(2025, 7, 13).expect("tick_near");
        let tick_future = UtcDate::new(2025, 7, 20).expect("tick_future");

        // 1. Prefer a prior tick in the 5..=120 day baseline window in SinglePass mode.
        assert_eq!(
            resolve_toggle_compare_epoch_a(
                &with_ticks(&[tick_old, tick_mid, tick_near, date_b]),
                date_b,
                SceneTemporalMode::SinglePass,
            ),
            Some(tick_mid)
        );
        // 2. If the only prior tick is < 5 days prior (e.g. adjacent swath), prefer it over -30d.
        assert_eq!(
            resolve_toggle_compare_epoch_a(
                &with_ticks(&[tick_near, date_b]),
                date_b,
                SceneTemporalMode::SinglePass,
            ),
            Some(tick_near)
        );
        // 3. If the only prior tick is > 120 days prior (seasonal archive), prefer it over -30d.
        assert_eq!(
            resolve_toggle_compare_epoch_a(
                &with_ticks(&[tick_old, date_b]),
                date_b,
                SceneTemporalMode::SinglePass,
            ),
            Some(tick_old)
        );
        // 4. Only fall back to date_b.add_days(-30) when zero prior ticks exist.
        assert_eq!(
            resolve_toggle_compare_epoch_a(
                &with_ticks(&[date_b, tick_future]),
                date_b,
                SceneTemporalMode::SinglePass,
            ),
            Some(date_b.add_days(-30))
        );
        assert_eq!(
            resolve_toggle_compare_epoch_a(&with_ticks(&[]), date_b, SceneTemporalMode::SinglePass),
            Some(date_b.add_days(-30))
        );

        // 5. Cloud-Free 14d mode anchors from winning_center_date and requires gap >= window_days (14d),
        //    preferring an eligible clear pass over closer overlapping or cloudy passes.
        let win_b = UtcDate::new(2025, 7, 10).expect("win_b");
        let overlapping_pass = UtcDate::new(2025, 7, 1).expect("overlapping_pass"); // 9d before win_b (< 14d!)
        let distinct_cloudy = UtcDate::new(2025, 6, 25).expect("distinct_cloudy"); // 15d before win_b, cloudy
        let distinct_clear = UtcDate::new(2025, 6, 18).expect("distinct_clear"); // 22d before win_b, clear
        let mut cf_summary = base_summary.clone();
        if let LayerSummaryKind::CatalogMosaic(ref mut cm) = cf_summary.kind {
            cm.winning_center_date = Some(win_b);
            cm.discovered_ticks = vec![
                DiscoveredTick::new(distinct_clear, Some(4.0), None, true),
                DiscoveredTick::new(distinct_cloudy, Some(95.0), None, false),
                DiscoveredTick::new(overlapping_pass, Some(6.0), None, true),
                DiscoveredTick::new(win_b, Some(2.0), None, true),
                DiscoveredTick::new(date_b, Some(50.0), None, false),
            ];
        }
        assert_eq!(
            resolve_toggle_compare_epoch_a(
                &[cf_summary],
                date_b,
                SceneTemporalMode::cloud_free_composite(14),
            ),
            Some(distinct_clear),
            "Cloud-Free 14d must pick a distinct eligible clear pass >= 14d before winning_center_date"
        );

        // 5a. Cloud-Free 14d with ONLY `winning_center_date` discovered must NEVER
        //     select `winning_center_date` (which is `< date_b`!); falls through to anchor - 30d.
        let mut cf_only_win = base_summary.clone();
        if let LayerSummaryKind::CatalogMosaic(ref mut cm) = cf_only_win.kind {
            cm.winning_center_date = Some(win_b);
            cm.discovered_ticks = vec![DiscoveredTick::new(win_b, Some(2.0), None, true)];
        }
        assert_eq!(
            resolve_toggle_compare_epoch_a(
                &[cf_only_win],
                date_b,
                SceneTemporalMode::cloud_free_composite(14),
            ),
            Some(win_b.add_days(-30)),
            "Cloud-Free 14d with only winning_center_date must fall back to anchor - 30d"
        );

        // 5b. Cloud-Free 14d with a 95%-cloud pass between `winning_center_date` and `date_b`
        //     (and even a 95%-cloud pass before `anchor`) must skip all cloudy passes and
        //     fall through to anchor - 30d.
        let cloudy_between = UtcDate::new(2025, 7, 12).expect("cloudy_between");
        let mut cf_cloudy_only = base_summary.clone();
        if let LayerSummaryKind::CatalogMosaic(ref mut cm) = cf_cloudy_only.kind {
            cm.winning_center_date = Some(win_b);
            cm.discovered_ticks = vec![
                DiscoveredTick::new(distinct_cloudy, Some(95.0), None, false),
                DiscoveredTick::new(win_b, Some(2.0), None, true),
                DiscoveredTick::new(cloudy_between, Some(95.0), None, false),
                DiscoveredTick::new(date_b, Some(90.0), None, false),
            ];
        }
        assert_eq!(
            resolve_toggle_compare_epoch_a(
                &[cf_cloudy_only],
                date_b,
                SceneTemporalMode::cloud_free_composite(14),
            ),
            Some(win_b.add_days(-30)),
            "Cloud-Free 14d must never open Compare on a 95%-cloud pass or winning_center_date"
        );

        // 5c. Cloud-Free 14d with only ticks within `< 14d` before `anchor`:
        //     - an eligible clear pass strictly `< anchor` is picked (distinct trailing window);
        //     - a cloudy pass strictly `< anchor` is skipped in favor of anchor - 30d.
        let near_clear = UtcDate::new(2025, 7, 5).expect("near_clear"); // 5d before win_b (< 14d)
        let mut cf_near_clear = base_summary.clone();
        if let LayerSummaryKind::CatalogMosaic(ref mut cm) = cf_near_clear.kind {
            cm.winning_center_date = Some(win_b);
            cm.discovered_ticks = vec![
                DiscoveredTick::new(near_clear, Some(5.0), None, true),
                DiscoveredTick::new(win_b, Some(2.0), None, true),
            ];
        }
        assert_eq!(
            resolve_toggle_compare_epoch_a(
                &[cf_near_clear],
                date_b,
                SceneTemporalMode::cloud_free_composite(14),
            ),
            Some(near_clear),
            "Cloud-Free 14d with only an eligible pass < 14d before anchor picks that pass (< anchor)"
        );

        let mut cf_near_cloudy = base_summary.clone();
        if let LayerSummaryKind::CatalogMosaic(ref mut cm) = cf_near_cloudy.kind {
            cm.winning_center_date = Some(win_b);
            cm.discovered_ticks = vec![
                DiscoveredTick::new(near_clear, Some(95.0), None, false),
                DiscoveredTick::new(win_b, Some(2.0), None, true),
            ];
        }
        assert_eq!(
            resolve_toggle_compare_epoch_a(
                &[cf_near_cloudy],
                date_b,
                SceneTemporalMode::cloud_free_composite(14),
            ),
            Some(win_b.add_days(-30)),
            "Cloud-Free 14d with only a cloudy pass < 14d before anchor must fall back to anchor - 30d"
        );

        scene.begin_shutdown();
        storage.begin_shutdown();
        scene.close_uploads();
        scene.finish_shutdown();
        storage.finish_shutdown();
    }

    #[test]
    fn cloud_free_composite_directional_anchor_prevents_backward_next_jumps() {
        use veldmap_core::clock::SceneTemporalMode;

        let d_nov05 = UtcDate::new(2026, 11, 5).expect("nov05");
        let d_nov10 = UtcDate::new(2026, 11, 10).expect("nov10");
        let d_nov15 = UtcDate::new(2026, 11, 15).expect("nov15");
        let d_nov18 = UtcDate::new(2026, 11, 18).expect("nov18");
        let d_nov28 = UtcDate::new(2026, 11, 28).expect("nov28");
        let d_dec01 = UtcDate::new(2026, 12, 1).expect("dec01");
        let d_dec02 = UtcDate::new(2026, 12, 2).expect("dec02");
        let today = UtcDate::new(2026, 12, 4).expect("today");
        let bounds = (SENTINEL2_ARCHIVE_MIN, today);
        let cf = SceneTemporalMode::cloud_free_composite(14);

        // 1. active = Nov 18, win = Nov 10 (with an interior eligible tick at Nov 15):
        //    Next must strictly advance past active_date (Nov 18) -> Some(Nov 28),
        //    never stepping backwards onto Nov 15; Prev skips past win (Nov 10) -> Some(Nov 05).
        let ticks_case1 = [
            DiscoveredTick::new(d_nov05, Some(5.0), None, true),
            DiscoveredTick::new(d_nov10, Some(0.0), None, true),
            DiscoveredTick::new(d_nov15, Some(22.0), None, true),
            DiscoveredTick::new(d_nov28, Some(4.0), None, true),
        ];
        assert_eq!(
            resolve_step_acquisition(
                TimelineSourceKind::CatalogMosaic,
                cf,
                d_nov18,
                Some(d_nov10),
                &ticks_case1,
                bounds,
                false,
                1,
                false,
            ),
            Some(d_nov28),
            "CloudFreeComposite Next must anchor at max(win, active) so it never jumps backwards to an interior pass"
        );
        assert_eq!(
            resolve_step_acquisition(
                TimelineSourceKind::CatalogMosaic,
                cf,
                d_nov18,
                Some(d_nov10),
                &ticks_case1,
                bounds,
                false,
                -1,
                false,
            ),
            Some(d_nov05),
            "CloudFreeComposite Prev must anchor at min(win, active) so it skips past the already-shown winning pass"
        );

        // 2. active = Dec 02, win = Nov 28, eligible tick at Dec 01 (inside window):
        //    Next must return None (never jumping backwards from Dec 02 to Dec 01!).
        let ticks_case2 = [
            DiscoveredTick::new(d_nov18, Some(8.0), None, true),
            DiscoveredTick::new(d_nov28, Some(0.0), None, true),
            DiscoveredTick::new(d_dec01, Some(30.0), None, true),
        ];
        assert_eq!(
            resolve_step_acquisition(
                TimelineSourceKind::CatalogMosaic,
                cf,
                d_dec02,
                Some(d_nov28),
                &ticks_case2,
                bounds,
                false,
                1,
                false,
            ),
            None,
            "CloudFreeComposite Next at Dec 02 with win=Nov 28 and interior tick Dec 01 must disable (None)"
        );
        assert_eq!(
            resolve_step_acquisition(
                TimelineSourceKind::CatalogMosaic,
                cf,
                d_dec02,
                Some(d_nov28),
                &ticks_case2,
                bounds,
                false,
                -1,
                false,
            ),
            Some(d_nov18)
        );

        // 3. GibsViirsOnly +1 from before archive_min snaps straight to archive_min
        //    (and -1 from after archive_max snaps straight to archive_max).
        let gibs_bounds = (GIBS_VIIRS_ARCHIVE_MIN, today);
        let pre_archive = UtcDate::new(2014, 6, 1).expect("pre_archive");
        let post_archive = UtcDate::new(2027, 1, 15).expect("post_archive");
        assert_eq!(
            resolve_step_acquisition(
                TimelineSourceKind::GibsViirsOnly,
                SceneTemporalMode::SinglePass,
                pre_archive,
                None,
                &[],
                gibs_bounds,
                false,
                1,
                false,
            ),
            Some(GIBS_VIIRS_ARCHIVE_MIN)
        );
        assert_eq!(
            resolve_step_acquisition(
                TimelineSourceKind::GibsViirsOnly,
                SceneTemporalMode::SinglePass,
                post_archive,
                None,
                &[],
                gibs_bounds,
                false,
                -1,
                false,
            ),
            Some(today)
        );
    }

    #[test]
    fn true_color_catalog_mosaic_keeps_qa_context_when_qa_mask_disabled() {
        let dir = TestTempDir::new("timeline-true-color-qa-availability");
        let paths = StoragePaths::with_root(dir.path());
        let wakeup: Wakeup = Arc::new(|| {});
        let mut storage = AppStorage::open(Arc::clone(&wakeup), Some(paths));
        let budget = MemoryBudget::default();
        let mut scene = SceneState::new(
            storage.settings().basemap_config(),
            None,
            storage.disk_cache(),
            storage.catalog_cache(),
            wakeup,
            &budget,
            OfflinePolicy::AirGapped,
        )
        .expect("scene init");

        // Sentinel-2 TrueColor opens with QA schema support even before any tile hydrates.
        let s2_id = scene
            .open_catalog_mosaic(CatalogMosaicOpenRequest {
                lens: CatalogMosaicLens::TrueColor,
                qa_mask_enabled: true,
                ..CatalogMosaicOpenRequest::default()
            })
            .expect("open S2 true color");

        let summaries_on = scene.overlays().layer_summaries_arc();
        let ctx_on = project_timeline_context(&summaries_on);
        let qa_on = ctx_on
            .qa
            .as_ref()
            .expect("Sentinel-2 TrueColor must expose QA context before/during loading");
        assert!(qa_on.mask_enabled);

        // Unchecking "Pixel Quality Mask" on TrueColor switches stream to Visual (TCI.tif),
        // yet `ctx.qa` MUST stay `Some(...)` with `mask_enabled == false` so users can re-enable it.
        assert!(scene.edit_overlay(
            s2_id,
            OverlayEdit::CatalogMosaic(CatalogMosaicEdit::BandMath(
                BandMathEdit::SetQaMaskEnabled(false),
            )),
        ));
        let summaries_off = scene.overlays().layer_summaries_arc();
        let ctx_off = project_timeline_context(&summaries_off);
        let qa_off = ctx_off
            .qa
            .as_ref()
            .expect("SetQaMaskEnabled(false) on TrueColor must NOT vanish ctx.qa");
        assert!(!qa_off.mask_enabled);

        // Re-enabling QA restores `mask_enabled == true`.
        assert!(scene.edit_overlay(
            s2_id,
            OverlayEdit::CatalogMosaic(CatalogMosaicEdit::BandMath(
                BandMathEdit::SetQaMaskEnabled(true),
            )),
        ));
        let summaries_re = scene.overlays().layer_summaries_arc();
        let ctx_re = project_timeline_context(&summaries_re);
        assert!(ctx_re.qa.as_ref().is_some_and(|q| q.mask_enabled));

        // QA-less sensor profiles (e.g. Sentinel-1 RTC SAR) must still report `ctx.qa == None`.
        let sar_id = scene
            .open_catalog_mosaic(CatalogMosaicOpenRequest {
                sensor_profile_id: Some("sentinel-1-rtc".to_owned()),
                lens: CatalogMosaicLens::TrueColor,
                qa_mask_enabled: true,
                ..CatalogMosaicOpenRequest::default()
            })
            .expect("open SAR mosaic");
        let summaries_sar = scene.overlays().layer_summaries_arc();
        let ctx_sar = project_timeline_context(&summaries_sar);
        assert_eq!(ctx_sar.active_temporal_layer, Some((sar_id, true)));
        assert!(
            ctx_sar.qa.is_none(),
            "QA-less sensor profile must not fabricate QA controls"
        );

        scene.begin_shutdown();
        storage.begin_shutdown();
        scene.close_uploads();
        scene.finish_shutdown();
        storage.finish_shutdown();
    }

    #[test]
    fn compare_stepping_enforces_strict_pre_a_lt_post_b_and_reconciles_local_timeline() {
        use std::path::PathBuf;
        use veldmap_core::clock::SceneTemporalMode;

        let d1 = UtcDate::new(2024, 7, 5).expect("d1");
        let d2 = UtcDate::new(2024, 7, 15).expect("d2");
        let d_cloudy = UtcDate::new(2024, 7, 20).expect("d_cloudy");
        let d3 = UtcDate::new(2024, 7, 25).expect("d3");
        let bounds = (d1, d3);
        let ticks = [
            DiscoveredTick::new(d1, Some(5.0), None, true),
            DiscoveredTick::new(d2, Some(10.0), None, true),
            DiscoveredTick::new(d_cloudy, Some(90.0), None, false),
            DiscoveredTick::new(d3, Some(8.0), None, true),
        ];

        // 1. PreA at d1, PostB at d2: Next for PreA cannot land on or cross d2;
        //    Prev for PostB cannot land on or cross d1.
        assert_eq!(
            resolve_step_acquisition_with_bound(
                TimelineSourceKind::CatalogMosaic,
                SceneTemporalMode::SinglePass,
                d1,
                None,
                &ticks,
                bounds,
                false,
                1,
                false,
                Some(CompareStepBound::StrictBefore(d2)),
            ),
            None,
            "PreA Next must disable instead of landing on epoch_b"
        );
        assert_eq!(
            resolve_step_acquisition_with_bound(
                TimelineSourceKind::CatalogMosaic,
                SceneTemporalMode::SinglePass,
                d2,
                None,
                &ticks,
                bounds,
                false,
                -1,
                false,
                Some(CompareStepBound::StrictAfter(d1)),
            ),
            None,
            "PostB Prev must disable instead of landing on epoch_a"
        );
        // When an eligible interior pass exists (A=d1, B=d3), both sides can step onto d2
        // without crossing the opposite epoch.
        assert_eq!(
            resolve_step_acquisition_with_bound(
                TimelineSourceKind::CatalogMosaic,
                SceneTemporalMode::SinglePass,
                d1,
                None,
                &ticks,
                bounds,
                false,
                1,
                false,
                Some(CompareStepBound::StrictBefore(d3)),
            ),
            Some(d2)
        );
        assert_eq!(
            resolve_step_acquisition_with_bound(
                TimelineSourceKind::CatalogMosaic,
                SceneTemporalMode::SinglePass,
                d3,
                None,
                &ticks,
                bounds,
                false,
                -1,
                false,
                Some(CompareStepBound::StrictAfter(d1)),
            ),
            Some(d2)
        );
        // LocalTimeline ignores CloudFreeComposite mode and supports Shift-stepping onto ineligible passes.
        assert_eq!(
            resolve_step_acquisition_with_bound(
                TimelineSourceKind::LocalTimeline,
                SceneTemporalMode::cloud_free_composite(14),
                d3,
                Some(d2),
                &ticks,
                bounds,
                false,
                -1,
                true,
                Some(CompareStepBound::StrictAfter(d2)),
            ),
            Some(d_cloudy)
        );

        // 2. StepEpochADays clamping into [archive_min, archive_max] strictly excluding epoch_b_date.
        let s2_bounds = (
            SENTINEL2_ARCHIVE_MIN,
            UtcDate::new(2026, 12, 4).expect("max"),
        );
        assert_eq!(
            clamp_step_epoch_a_days(d1, d2, 30, s2_bounds),
            Some(d2.add_days(-1)),
            "+30d must clamp to epoch_b - 1d instead of crossing epoch_b"
        );
        assert_eq!(
            clamp_step_epoch_a_days(d2.add_days(-7), d2, 7, s2_bounds),
            Some(d2.add_days(-1)),
            "+7d landing exactly on epoch_b must exclude epoch_b"
        );
        assert_eq!(
            clamp_step_epoch_a_days(d2.add_days(-1), d2, 7, s2_bounds),
            None,
            "already at epoch_b - 1d stepping forward must be a no-op"
        );
        assert_eq!(
            clamp_step_epoch_a_days(SENTINEL2_ARCHIVE_MIN.add_days(3), d2, -30, s2_bounds),
            Some(SENTINEL2_ARCHIVE_MIN),
            "-30d must clamp to archive_min"
        );
        assert_eq!(
            clamp_step_epoch_a_days(d1, d1, -7, (d1, d3)),
            None,
            "when epoch_b == archive_min, no valid PreA < epoch_b exists"
        );

        // 3. LocalTimeline explicit calendar pick targeting the opposite epoch reconciles
        //    SceneClock::comparison back to the layer's actual (ref_idx, active_idx).
        let dir = TestTempDir::new("timeline-local-compare-reconcile");
        let paths = StoragePaths::with_root(dir.path());
        let wakeup: Wakeup = Arc::new(|| {});
        let mut storage = AppStorage::open(Arc::clone(&wakeup), Some(paths));
        let budget = MemoryBudget::default();
        let mut scene = SceneState::new(
            storage.settings().basemap_config(),
            None,
            storage.disk_cache(),
            storage.catalog_cache(),
            wakeup,
            &budget,
            OfflinePolicy::AirGapped,
        )
        .expect("scene init");

        let make_epoch = |iso: &str| TimelineEpochSpec {
            label: iso.to_owned(),
            date_label: iso.to_owned(),
            sort_key: iso.to_owned(),
            cloud_cover: None,
            source: TimelineEpochSourceSpec::LocalSingle {
                path: PathBuf::from(format!("missing_{iso}.tif")),
                crs_override: None,
            },
        };
        let mut req = TimelineOpenRequest::new_default(
            "Local Folder".to_owned(),
            vec![
                make_epoch("2024-07-05"),
                make_epoch("2024-07-15"),
                make_epoch("2024-07-25"),
            ],
        );
        req.active_idx = Some(1);
        req.compare = Some(TimelineCompareMode::EpochSwipe { ref_idx: 0 });
        let _tl_id = scene.open_timeline(req).expect("open timeline");
        assert!(scene.set_scene_clock_date(d2));
        assert!(scene.pin_scene_clock_comparison(d1, d2));

        // Calendar pick sets PostB onto Epoch A (d1): LocalTimeline swaps ref_idx to 1 (d2)
        // and active_idx to 0 (d1) — SceneClock::comparison MUST reconcile to (d2, d1).
        let _ = apply_ribbon_active_date_on_scene(&mut scene, d1);
        let cmp_after_b_pick = scene.scene_clock().comparison().expect("cmp");
        assert_eq!(cmp_after_b_pick.epoch_a_date(), d2);
        assert_eq!(cmp_after_b_pick.epoch_b_date(), d1);
        assert_eq!(scene.scene_clock().active_date(), d1);

        // Calendar pick sets PreA onto current PostB (d1): LocalTimeline rejects ref_idx == active_idx
        // and retains ref_idx=1 (d2) — SceneClock::comparison MUST stay reconciled at (d2, d1).
        let changed = apply_ribbon_epoch_a_on_scene(&mut scene, d1);
        assert!(
            !changed,
            "rejected same-epoch PreA pick must be a clean no-op"
        );
        let cmp_after_a_pick = scene.scene_clock().comparison().expect("cmp");
        assert_eq!(cmp_after_a_pick.epoch_a_date(), d2);
        assert_eq!(cmp_after_a_pick.epoch_b_date(), d1);

        // Verify LocalTimeline layer summary matches SceneClock 1:1.
        let summaries = scene.overlays().layer_summaries_arc();
        let LayerSummaryKind::Timeline(tl) = &summaries[0].kind else {
            panic!("expected Timeline summary");
        };
        assert_eq!(tl.compare.ref_idx(), Some(1));
        assert_eq!(tl.active_idx, 0);

        scene.begin_shutdown();
        storage.begin_shutdown();
        scene.close_uploads();
        scene.finish_shutdown();
        storage.finish_shutdown();
    }
}
