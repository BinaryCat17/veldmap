//! Contextual floating Timeline action dispatch for [`VeldmapApp`].

use veldmap_core::clock::SceneEpochComparison;

use crate::layers::{
    CatalogMosaicCompareMode, CatalogMosaicEdit, LayerId, LayerSummary, LayerSummaryKind,
    OverlayEdit, TimelineCompareMode, TimelineEdit, TimelineSummary, find_primary_temporal_layer,
};
use crate::scene::SceneState;
use crate::ui::hud::CompareDatesChoice;
use crate::ui::timeline::{
    TimelineAction, collect_unique_acquisition_dates, step_acquisition_date,
};

use super::super::VeldmapApp;
use super::super::tools::exit_all_temporal_comparisons;

/// Resolve the default pre-event `Epoch A` date for `ToggleCompare`, returning
/// `None` when no temporal layer (`CatalogMosaic` or `Timeline`) is loaded so
/// `scene_clock.comparison()` is never pinned without a temporal layer.
fn resolve_toggle_compare_epoch_a(
    summaries: &[LayerSummary],
    date_b: veldmap_core::clock::UtcDate,
) -> Option<veldmap_core::clock::UtcDate> {
    let primary = find_primary_temporal_layer(summaries)?;
    let prior_tick = match &primary.kind {
        LayerSummaryKind::CatalogMosaic(cm) => cm
            .discovered_ticks
            .iter()
            .rev()
            .find(|t| {
                let gap = date_b.days_since(t.date);
                (5..=120).contains(&gap)
            })
            .or_else(|| cm.discovered_ticks.iter().rev().find(|t| t.date < date_b))
            .map(|t| t.date),
        LayerSummaryKind::Timeline(tl) => tl
            .active_idx
            .checked_sub(1)
            .and_then(|idx| tl.epochs.get(idx))
            .and_then(|ep| veldmap_core::clock::UtcDate::parse_iso(&ep.date_label)),
        _ => None,
    };
    Some(prior_tick.unwrap_or_else(|| date_b.add_days(-30)))
}

/// Pin `scene_clock.comparison()` on `scene` only when a temporal layer exists.
fn try_pin_compare_on_scene(scene: &mut SceneState) -> bool {
    let date_b = scene.scene_clock().active_date();
    let summaries = scene.overlays().layer_summaries_arc();
    let Some(date_a) = resolve_toggle_compare_epoch_a(&summaries, date_b) else {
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

impl VeldmapApp {
    fn nearest_timeline_epoch_idx(
        tl: &TimelineSummary,
        target: veldmap_core::clock::UtcDate,
    ) -> Option<usize> {
        let dates: Vec<Option<veldmap_core::clock::UtcDate>> = tl
            .epochs
            .iter()
            .map(|ep| veldmap_core::clock::UtcDate::parse_iso(&ep.date_label))
            .collect();
        veldmap_core::clock::nearest_date_index(target, &dates)
    }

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
                    .and_then(|cmp| Self::nearest_timeline_epoch_idx(tl, cmp.epoch_a_date()))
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
                    .and_then(|cmp| Self::nearest_timeline_epoch_idx(tl, cmp.epoch_a_date()))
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

    pub(in crate::app) fn apply_ribbon_active_date(
        &mut self,
        target: veldmap_core::clock::UtcDate,
    ) -> bool {
        let mut changed = self.scene.set_scene_clock_date(target);
        if let Some(cmp) = self.scene.scene_clock().comparison()
            && cmp.epoch_b_date() != target
        {
            changed |= self
                .scene
                .pin_scene_clock_comparison(cmp.epoch_a_date(), target);
        }
        if changed {
            self.scene_clock_user_set = true;
        }
        changed
    }

    fn apply_ribbon_epoch_a(&mut self, next_a: veldmap_core::clock::UtcDate) -> bool {
        let Some(cmp) = self.scene.scene_clock().comparison() else {
            return false;
        };
        if !self
            .scene
            .pin_scene_clock_comparison(next_a, cmp.epoch_b_date())
        {
            return false;
        }
        self.scene_clock_user_set = true;
        let summaries = self.scene.overlays().layer_summaries_arc();
        if let Some(primary) = find_primary_temporal_layer(&summaries)
            && let LayerSummaryKind::Timeline(tl) = &primary.kind
            && let Some(next_ref) = Self::nearest_timeline_epoch_idx(tl, next_a)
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
                let _ = self.scene.edit_overlay(
                    primary.id,
                    OverlayEdit::Timeline(TimelineEdit::SetCompareMode(mode)),
                );
            }
        }
        true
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
                TimelineAction::StepDays(delta) => {
                    let next = self.scene.scene_clock().active_date().add_days(delta);
                    if self.apply_ribbon_active_date(next) {
                        session_dirty = true;
                        needs_repaint = true;
                    }
                }
                TimelineAction::StepAcquisition(direction) => {
                    let summaries = self.scene.overlays().layer_summaries_arc();
                    let ticks = collect_unique_acquisition_dates(&summaries);
                    let current = self.scene.scene_clock().active_date();
                    let next = step_acquisition_date(current, &ticks, direction);
                    if self.apply_ribbon_active_date(next) {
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
                        let next_a = cmp.epoch_a_date().add_days(delta);
                        if self.apply_ribbon_epoch_a(next_a) {
                            session_dirty = true;
                            needs_repaint = true;
                        }
                    }
                }
                TimelineAction::StepEpochAAcquisition(direction) => {
                    if let Some(cmp) = self.scene.scene_clock().comparison() {
                        let summaries = self.scene.overlays().layer_summaries_arc();
                        let ticks = collect_unique_acquisition_dates(&summaries);
                        let next_a = step_acquisition_date(cmp.epoch_a_date(), &ticks, direction);
                        if self.apply_ribbon_epoch_a(next_a) {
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

    use crate::layers::{CatalogMosaicLens, CatalogMosaicOpenRequest};
    use crate::scene::{OfflinePolicy, SceneState};
    use crate::storage::AppStorage;
    use crate::ui::timeline::step_acquisition_date;

    use super::{restore_or_pin_compare_dates, suspend_compare_dates, try_pin_compare_on_scene};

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
    fn acquisition_tick_stepping_snaps_to_unique_dates_and_falls_back_to_one_day() {
        let d1 = UtcDate::new(2024, 7, 5).expect("d1");
        let d2 = UtcDate::new(2024, 7, 15).expect("d2");
        let d3 = UtcDate::new(2024, 7, 25).expect("d3");
        let ticks = [d1, d2, d3];

        // Snap backward/forward from exact ticks.
        assert_eq!(step_acquisition_date(d2, &ticks, -1), d1);
        assert_eq!(step_acquisition_date(d2, &ticks, 1), d3);

        // Snap from dates between ticks.
        let between = UtcDate::new(2024, 7, 10).expect("between");
        assert_eq!(step_acquisition_date(between, &ticks, -1), d1);
        assert_eq!(step_acquisition_date(between, &ticks, 1), d2);

        // Fall back to ±1 calendar day past the earliest/latest tick or with zero ticks.
        assert_eq!(step_acquisition_date(d1, &ticks, -1), d1.add_days(-1));
        assert_eq!(step_acquisition_date(d3, &ticks, 1), d3.add_days(1));
        assert_eq!(step_acquisition_date(d2, &[], -1), d2.add_days(-1));
        assert_eq!(step_acquisition_date(d2, &[], 1), d2.add_days(1));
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

        // 1. Prefer a prior tick in the 5..=120 day baseline window when present.
        assert_eq!(
            resolve_toggle_compare_epoch_a(
                &with_ticks(&[tick_old, tick_mid, tick_near, date_b]),
                date_b
            ),
            Some(tick_mid)
        );
        // 2. If the only prior tick is < 5 days prior (e.g. adjacent swath), prefer it over -30d.
        assert_eq!(
            resolve_toggle_compare_epoch_a(&with_ticks(&[tick_near, date_b]), date_b),
            Some(tick_near)
        );
        // 3. If the only prior tick is > 120 days prior (seasonal archive), prefer it over -30d.
        assert_eq!(
            resolve_toggle_compare_epoch_a(&with_ticks(&[tick_old, date_b]), date_b),
            Some(tick_old)
        );
        // 4. Only fall back to date_b.add_days(-30) when zero prior ticks exist.
        assert_eq!(
            resolve_toggle_compare_epoch_a(&with_ticks(&[date_b, tick_future]), date_b),
            Some(date_b.add_days(-30))
        );
        assert_eq!(
            resolve_toggle_compare_epoch_a(&with_ticks(&[]), date_b),
            Some(date_b.add_days(-30))
        );

        scene.begin_shutdown();
        storage.begin_shutdown();
        scene.close_uploads();
        scene.finish_shutdown();
        storage.finish_shutdown();
    }
}
