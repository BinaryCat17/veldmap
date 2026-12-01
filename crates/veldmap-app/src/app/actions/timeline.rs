//! Viewport-docked Timeline Ribbon & Resolution/Metered HUD action dispatch
//! for [`VeldmapApp`].

use crate::layers::{
    CatalogMosaicCompareMode, CatalogMosaicEdit, LayerSummaryKind, OverlayEdit,
    TimelineCompareMode, TimelineEdit, TimelineSummary, find_primary_temporal_layer,
};
use crate::ui::timeline_ribbon::{RibbonCompareChoice, TimelineRibbonAction};

use super::super::VeldmapApp;
use super::super::viewport_input::ViewportToolMode;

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

    fn apply_ribbon_compare_choice(&mut self, choice: RibbonCompareChoice) -> bool {
        let summaries = self.scene.overlays().layer_summaries_arc();
        let Some(primary) = find_primary_temporal_layer(&summaries) else {
            return false;
        };
        let id = primary.id;
        match &primary.kind {
            LayerSummaryKind::CatalogMosaic(_) => {
                let mode = match choice {
                    RibbonCompareChoice::Off => CatalogMosaicCompareMode::Single,
                    RibbonCompareChoice::EpochSwipe => CatalogMosaicCompareMode::EpochSwipe,
                    RibbonCompareChoice::ScalarDiff => CatalogMosaicCompareMode::ScalarDiff,
                    RibbonCompareChoice::CrossFade => {
                        CatalogMosaicCompareMode::CrossFade { blend_t: 0.5 }
                    }
                };
                let changed = self.scene.edit_overlay(
                    id,
                    OverlayEdit::CatalogMosaic(CatalogMosaicEdit::SetCompareMode(mode)),
                );
                if matches!(choice, RibbonCompareChoice::EpochSwipe) {
                    self.activate_intra_layer_swipe(id);
                    return true;
                } else if self.swipe.intra_layer_id() == Some(id) {
                    self.set_viewport_tool(ViewportToolMode::Navigate, None);
                    return true;
                }
                changed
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
                let mode = match (choice, ref_idx) {
                    (RibbonCompareChoice::Off, _) | (_, None) => TimelineCompareMode::Single,
                    (RibbonCompareChoice::EpochSwipe, Some(r)) => {
                        TimelineCompareMode::EpochSwipe { ref_idx: r }
                    }
                    (RibbonCompareChoice::ScalarDiff, Some(r)) => {
                        TimelineCompareMode::ScalarDiff { ref_idx: r }
                    }
                    (RibbonCompareChoice::CrossFade, Some(r)) => TimelineCompareMode::CrossFade {
                        ref_idx: r,
                        blend_t: 0.5,
                    },
                };
                let changed = self.scene.edit_overlay(
                    id,
                    OverlayEdit::Timeline(TimelineEdit::SetCompareMode(mode)),
                );
                if matches!(choice, RibbonCompareChoice::EpochSwipe) && ref_idx.is_some() {
                    self.activate_intra_layer_swipe(id);
                    return true;
                } else if self.swipe.intra_layer_id() == Some(id) {
                    self.set_viewport_tool(ViewportToolMode::Navigate, None);
                    return true;
                }
                changed
            }
            _ => false,
        }
    }

    fn apply_ribbon_active_date(&mut self, target: veldmap_core::clock::UtcDate) -> bool {
        let mut changed = self.scene.set_scene_clock_date(target);
        if let Some(cmp) = self.scene.scene_clock().comparison()
            && cmp.epoch_b_date() != target
        {
            changed |= self
                .scene
                .pin_scene_clock_comparison(cmp.epoch_a_date(), target);
        }
        if changed {
            self.sync_gibs_date_from_clock();
        }
        changed
    }

    pub(in crate::app) fn apply_timeline_ribbon_actions(
        &mut self,
        actions: Vec<TimelineRibbonAction>,
    ) -> bool {
        let mut needs_repaint = false;
        let mut session_dirty = false;
        for action in actions {
            match action {
                TimelineRibbonAction::SetDate(date) => {
                    needs_repaint |= self.apply_ribbon_active_date(date);
                }
                TimelineRibbonAction::StepDays(delta) => {
                    let next = self.scene.scene_clock().active_date().add_days(delta);
                    needs_repaint |= self.apply_ribbon_active_date(next);
                }
                TimelineRibbonAction::SetMode(mode) => {
                    if self.scene.set_scene_clock_mode(mode) {
                        session_dirty = true;
                        needs_repaint = true;
                    }
                }
                TimelineRibbonAction::ToggleCompare => {
                    let mut changed = false;
                    if self.scene.scene_clock().comparison().is_some() {
                        changed |= self.apply_ribbon_compare_choice(RibbonCompareChoice::Off);
                        changed |= self.scene.clear_scene_clock_comparison();
                    } else {
                        let date_b = self.scene.scene_clock().active_date();
                        // Prefer a prior discovered acquisition on the primary temporal layer.
                        let summaries = self.scene.overlays().layer_summaries_arc();
                        let prior_tick =
                            find_primary_temporal_layer(&summaries).and_then(|l| match &l.kind {
                                LayerSummaryKind::CatalogMosaic(cm) => cm
                                    .discovered_ticks
                                    .iter()
                                    .rev()
                                    .find(|(d, _)| {
                                        let gap = date_b.days_since(*d);
                                        (5..=120).contains(&gap)
                                    })
                                    .map(|(d, _)| *d),
                                LayerSummaryKind::Timeline(tl) => tl
                                    .active_idx
                                    .checked_sub(1)
                                    .and_then(|idx| tl.epochs.get(idx))
                                    .and_then(|ep| {
                                        veldmap_core::clock::UtcDate::parse_iso(&ep.date_label)
                                    }),
                                _ => None,
                            });
                        let date_a = prior_tick.unwrap_or_else(|| date_b.add_days(-30));
                        changed |= self.scene.pin_scene_clock_comparison(date_a, date_b);
                        changed |=
                            self.apply_ribbon_compare_choice(RibbonCompareChoice::EpochSwipe);
                    }
                    if changed {
                        session_dirty = true;
                        needs_repaint = true;
                    }
                }
                TimelineRibbonAction::SetCompareChoice(choice) => {
                    if matches!(choice, RibbonCompareChoice::Off) {
                        let _ = self.apply_ribbon_compare_choice(RibbonCompareChoice::Off);
                        let _ = self.scene.clear_scene_clock_comparison();
                        session_dirty = true;
                        needs_repaint = true;
                    } else if self.apply_ribbon_compare_choice(choice) {
                        session_dirty = true;
                        needs_repaint = true;
                    }
                }
                TimelineRibbonAction::StepEpochADays(delta) => {
                    if let Some(cmp) = self.scene.scene_clock().comparison() {
                        let next_a = cmp.epoch_a_date().add_days(delta);
                        if self
                            .scene
                            .pin_scene_clock_comparison(next_a, cmp.epoch_b_date())
                        {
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
                            session_dirty = true;
                            needs_repaint = true;
                        }
                    }
                }
                TimelineRibbonAction::SetMaxCloudCover {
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
                TimelineRibbonAction::SetAutoStreamPaused(paused) => {
                    match self.scene.set_scene_clock_paused(paused) {
                        Ok(changed) => {
                            if changed {
                                self.set_status_notice(if paused {
                                    "Live streaming paused (Metered; serving warm caches)."
                                        .to_owned()
                                } else {
                                    "Live streaming resumed.".to_owned()
                                });
                                session_dirty = true;
                                needs_repaint = true;
                            }
                        }
                        Err(err) => {
                            self.set_status_notice(err);
                            needs_repaint = true;
                        }
                    }
                }
            }
        }
        if session_dirty {
            self.persist_session_snapshot(false, &[]);
        }
        needs_repaint
    }
}
