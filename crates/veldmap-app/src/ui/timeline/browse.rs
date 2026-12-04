//! Decoupled Timeline browse-window state and zero-dead-click acquisition pass
//! stepping logic.
//!
//! Strictly presentation-only (`ui_forbidden`-compliant).

use veldmap_core::clock::{SceneEpochComparison, SceneTemporalMode, UtcDate};

use crate::layers::DiscoveredTick;

/// Earliest Sentinel-2 L2A archive date (`2017-01-01`).
pub(crate) const SENTINEL2_ARCHIVE_MIN: UtcDate = match UtcDate::new(2017, 1, 1) {
    Some(d) => d,
    None => unreachable!(),
};

/// Earliest NASA GIBS VIIRS SNPP daily imagery date (`2015-11-24`).
pub(crate) const GIBS_VIIRS_ARCHIVE_MIN: UtcDate = match UtcDate::new(2015, 11, 24) {
    Some(d) => d,
    None => unreachable!(),
};

/// Default rolling Timeline browse window span in days (`30` = 1 month).
pub(crate) const DEFAULT_BROWSE_SPAN_DAYS: i64 = 30;

/// Inline browse-window span presets shown on Row 1 of the Timeline dock.
pub(crate) const BROWSE_SPAN_PRESETS: [(i64, &str); 4] =
    [(30, "1M"), (90, "3M"), (180, "6M"), (365, "1Y")];

/// Active temporal source driving adaptive Timeline chrome & bounds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum TimelineSourceKind {
    /// Live STAC / Sentinel-2 `CatalogMosaic` (full archive `2017-01-01..=today`,
    /// Single/Cloud-Free toggle, Clouds & Mask popover, Compare).
    #[default]
    CatalogMosaic,
    /// Local dated-folder `Timeline` (no `CatalogMosaic`; clamped to natural
    /// folder bounds, hides Cloud-Free & archive span presets, keeps Compare & ticks).
    LocalTimeline,
    /// `NasaGibsViirs` daily basemap only (no temporal raster layers; compact
    /// Date Picker + window scrubber `2015-11-24..=today`, hides Single/Cloud-Free,
    /// Clouds & Mask, and Compare).
    GibsViirsOnly,
}

/// Browse window span mode for the decoupled Timeline scrubber.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TimelineBrowseSpan {
    /// Rolling window of `days` (`30` = 1M default, `90` = 3M, `180` = 6M, `365` = 1Y).
    Days(i64),
    /// Explicit user-selected custom `[start, end]` range.
    Custom { start: UtcDate, end: UtcDate },
}

impl Default for TimelineBrowseSpan {
    fn default() -> Self {
        Self::Days(DEFAULT_BROWSE_SPAN_DAYS)
    }
}

/// Persistent UI browse-window state decoupled from `discovered_ticks` so
/// users are never trapped inside a single cached STAC month.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TimelineBrowseState {
    pub(crate) span: TimelineBrowseSpan,
    pub(crate) anchor_end: Option<UtcDate>,
    last_active_date: Option<UtcDate>,
}

impl TimelineBrowseState {
    /// Compute the default end date for a rolling window of `span` days around
    /// `clamped_active`: when `clamped_active` lies within `span` days of
    /// `max_d` (e.g. `today - 2d`), anchor cleanly to `[max_d - span, max_d]`
    /// with zero future padding; otherwise center cleanly on `clamped_active`.
    fn default_rolling_end(
        clamped_active: UtcDate,
        span: i64,
        min_d: UtcDate,
        max_d: UtcDate,
    ) -> UtcDate {
        let mut end = if max_d.days_since(clamped_active) <= span {
            max_d
        } else {
            clamped_active.add_days(span / 2).min(max_d)
        };
        let start = end.add_days(-span).max(min_d);
        if end.days_since(start) < span && start == min_d {
            end = min_d.add_days(span).min(max_d);
        }
        end.clamp(min_d, max_d)
    }

    /// Resolve the active `[window_start, window_end]` clamped to
    /// `[archive_min, archive_max]`, automatically recentering whenever
    /// `active_date` moves outside the visible window (while preserving
    /// explicit `«`/`»` window pans when `active_date` itself did not change).
    pub(crate) fn resolve_window(
        &mut self,
        active_date: UtcDate,
        archive_min: UtcDate,
        archive_max: UtcDate,
        comparison: Option<SceneEpochComparison>,
    ) -> (UtcDate, UtcDate) {
        let (min_d, max_d) = if archive_min <= archive_max {
            (archive_min, archive_max)
        } else {
            (archive_max, archive_min)
        };
        let clamped_active = active_date.clamp(min_d, max_d);
        let active_moved = self.last_active_date != Some(clamped_active);
        self.last_active_date = Some(clamped_active);

        let (mut lo, mut hi) = match self.span {
            TimelineBrowseSpan::Days(raw_days) => {
                let span = raw_days.max(7);
                let mut end = self
                    .anchor_end
                    .unwrap_or_else(|| {
                        Self::default_rolling_end(clamped_active, span, min_d, max_d)
                    })
                    .clamp(min_d, max_d);
                let mut start = end.add_days(-span).max(min_d);
                if end.days_since(start) < span && start == min_d {
                    end = min_d.add_days(span).min(max_d);
                }
                if (active_moved || self.anchor_end.is_none())
                    && (clamped_active < start || clamped_active > end)
                {
                    end = Self::default_rolling_end(clamped_active, span, min_d, max_d);
                    start = end.add_days(-span).max(min_d);
                    if start > clamped_active {
                        start = clamped_active;
                        end = start.add_days(span).min(max_d);
                    }
                    self.anchor_end = Some(end);
                } else if self.anchor_end.is_none() {
                    self.anchor_end = Some(end);
                }
                (start, end)
            }
            TimelineBrowseSpan::Custom { start, end } => {
                let mut s = start.min(end).clamp(min_d, max_d);
                let mut e = start.max(end).clamp(min_d, max_d);
                if active_moved && (clamped_active < s || clamped_active > e) {
                    let width = e.days_since(s).max(7);
                    e = Self::default_rolling_end(clamped_active, width, min_d, max_d);
                    s = e.add_days(-width).max(min_d);
                    if s > clamped_active {
                        s = clamped_active;
                        e = s.add_days(width).min(max_d);
                    }
                    self.span = TimelineBrowseSpan::Custom { start: s, end: e };
                    self.anchor_end = Some(e);
                }
                (s, e)
            }
        };

        if let Some(cmp) = comparison {
            let ca = cmp.epoch_a_date().clamp(min_d, max_d);
            let cb = cmp.epoch_b_date().clamp(min_d, max_d);
            lo = lo.min(ca).min(cb);
            hi = hi.max(ca).max(cb);
        }

        (lo, hi)
    }

    /// Switch to a rolling span preset (`1M`, `3M`, `6M`, `1Y`) anchored
    /// cleanly to `[today - span, today]` when near today or centered around
    /// historical `active_date`.
    pub(crate) fn set_span_days(
        &mut self,
        days: i64,
        active_date: UtcDate,
        archive_min: UtcDate,
        archive_max: UtcDate,
    ) {
        let span = days.max(7);
        let (min_d, max_d) = if archive_min <= archive_max {
            (archive_min, archive_max)
        } else {
            (archive_max, archive_min)
        };
        let clamped = active_date.clamp(min_d, max_d);
        let end = Self::default_rolling_end(clamped, span, min_d, max_d);
        self.span = TimelineBrowseSpan::Days(span);
        self.anchor_end = Some(end);
        self.last_active_date = Some(clamped);
    }

    /// Set an explicit custom `[start, end]` browse period clamped to archive bounds.
    pub(crate) fn set_custom_range(
        &mut self,
        start: UtcDate,
        end: UtcDate,
        archive_min: UtcDate,
        archive_max: UtcDate,
    ) {
        let (min_d, max_d) = if archive_min <= archive_max {
            (archive_min, archive_max)
        } else {
            (archive_max, archive_min)
        };
        let lo = start.min(end).clamp(min_d, max_d);
        let hi = start.max(end).clamp(min_d, max_d);
        self.span = TimelineBrowseSpan::Custom { start: lo, end: hi };
        self.anchor_end = Some(hi);
    }

    /// Shift the browse window backward (`direction < 0`) or forward
    /// (`direction > 0`) by 1 span without forcing `active_date` to jump.
    pub(crate) fn shift_window(
        &mut self,
        direction: i8,
        active_date: UtcDate,
        archive_min: UtcDate,
        archive_max: UtcDate,
    ) {
        let sign = i64::from(direction.signum());
        if sign == 0 {
            return;
        }
        let (min_d, max_d) = if archive_min <= archive_max {
            (archive_min, archive_max)
        } else {
            (archive_max, archive_min)
        };
        let (cur_lo, cur_hi) = self.resolve_window(active_date, min_d, max_d, None);
        let step = cur_hi.days_since(cur_lo).max(30);
        match self.span {
            TimelineBrowseSpan::Days(span_days) => {
                let span = span_days.max(7);
                let min_end = min_d.add_days(span).min(max_d);
                let next_end = cur_hi.add_days(sign * step).clamp(min_end, max_d);
                self.anchor_end = Some(next_end);
            }
            TimelineBrowseSpan::Custom { start, end } => {
                let width = end.days_since(start).max(1);
                let mut next_lo = cur_lo.add_days(sign * step);
                let mut next_hi = next_lo.add_days(width);
                if next_lo < min_d {
                    next_lo = min_d;
                    next_hi = min_d.add_days(width).min(max_d);
                } else if next_hi > max_d {
                    next_hi = max_d;
                    next_lo = max_d.add_days(-width).max(min_d);
                }
                self.span = TimelineBrowseSpan::Custom {
                    start: next_lo,
                    end: next_hi,
                };
                self.anchor_end = Some(next_hi);
            }
        }
    }
}

/// Optional strict ordering bound enforced when stepping one epoch while
/// `Compare A <-> B` is active so `PreA < PostB` never lands on or crosses the
/// opposite epoch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CompareStepBound {
    /// Stepping `PreA`: candidate date must be strictly earlier than `epoch_b`.
    StrictBefore(UtcDate),
    /// Stepping `PostB`: candidate date must be strictly later than `epoch_a`.
    StrictAfter(UtcDate),
}

impl CompareStepBound {
    /// Return `true` when `candidate` strictly satisfies this compare ordering
    /// bound.
    pub(crate) fn allows(self, candidate: UtcDate) -> bool {
        match self {
            Self::StrictBefore(epoch_b) => candidate < epoch_b,
            Self::StrictAfter(epoch_a) => candidate > epoch_a,
        }
    }
}

/// Clamp a relative `Ref A` day-offset step (`-30d`, `-7d`, `+7d`, `+30d`) into
/// `[archive_min, archive_max]` while strictly excluding `epoch_b_date` and
/// preserving `next_a < epoch_b_date`.
pub(crate) fn clamp_step_epoch_a_days(
    epoch_a: UtcDate,
    epoch_b: UtcDate,
    delta: i64,
    archive_bounds: (UtcDate, UtcDate),
) -> Option<UtcDate> {
    if delta == 0 {
        return None;
    }
    let (min_d, max_d) = if archive_bounds.0 <= archive_bounds.1 {
        archive_bounds
    } else {
        (archive_bounds.1, archive_bounds.0)
    };
    let upper = max_d.min(epoch_b.add_days(-1));
    if min_d > upper {
        return None;
    }
    let next = epoch_a.add_days(delta).clamp(min_d, upper);
    (next != epoch_a && next < epoch_b).then_some(next)
}

/// Resolve the exact previous (`direction < 0`) or next (`direction > 0`)
/// target acquisition pass for zero-dead-click navigation:
///
/// - **`GibsViirsOnly`**: steps `±1` calendar day clamped strictly inside
///   `[archive_min, archive_max]`, snapping straight to `archive_min` when
///   stepping forward from before the archive start (and symmetrically to
///   `archive_max` when stepping backward from past the archive end).
/// - **`CatalogMosaic`** when `too_coarse && ticks.is_empty()` (orbital zoom):
///   returns `None` so `◀ Prev` / `Next ▶` disable cleanly instead of crawling
///   `±1` calendar day with zero imagery.
/// - **`CloudFreeComposite`** (only on `CatalogMosaic`): anchors directionally
///   so `Prev` skips past `winning_center_date.min(current_date)` (never
///   repeating the currently displayed pass) and `Next` strictly advances past
///   `winning_center_date.max(current_date)` (never stepping backwards onto an
///   interior pass inside the current trailing window), returning `None` at
///   the earliest/latest discovered eligible pass.
/// - **`SinglePass`** (and non-catalog sources / Epoch A stepping): steps
///   strictly over discovered passes (eligible passes by default, or all
///   discovered passes when `include_ineligible` is `true`), returning `None`
///   past the earliest/latest pass instead of silently landing on empty dates.
/// - **`compare_bound`**: when `Compare A <-> B` is active, enforces strict
///   `PreA < PostB` ordering so stepping never lands on or crosses the
///   opposite epoch.
#[expect(
    clippy::too_many_arguments,
    reason = "Zero-dead-click stepping requires source kind, mode, active/winning dates, ticks, bounds, coarseness, direction, filter flag, and optional compare bound."
)]
pub(crate) fn resolve_step_acquisition_with_bound(
    source_kind: TimelineSourceKind,
    mode: SceneTemporalMode,
    current_date: UtcDate,
    winning_center_date: Option<UtcDate>,
    ticks: &[DiscoveredTick],
    archive_bounds: (UtcDate, UtcDate),
    too_coarse: bool,
    direction: i8,
    include_ineligible: bool,
    compare_bound: Option<CompareStepBound>,
) -> Option<UtcDate> {
    let sign = direction.signum();
    if sign == 0 {
        return None;
    }
    let (min_d, max_d) = if archive_bounds.0 <= archive_bounds.1 {
        archive_bounds
    } else {
        (archive_bounds.1, archive_bounds.0)
    };

    if source_kind == TimelineSourceKind::GibsViirsOnly {
        let candidate = if sign < 0 {
            if current_date > max_d {
                max_d
            } else if current_date > min_d {
                current_date.add_days(-1)
            } else {
                return None;
            }
        } else if current_date < min_d {
            min_d
        } else if current_date < max_d {
            current_date.add_days(1)
        } else {
            return None;
        };
        return compare_bound
            .is_none_or(|bound| bound.allows(candidate))
            .then_some(candidate);
    }

    if source_kind == TimelineSourceKind::CatalogMosaic && too_coarse && ticks.is_empty() {
        return None;
    }
    if ticks.is_empty() {
        return None;
    }

    let effective_mode = if source_kind == TimelineSourceKind::CatalogMosaic {
        mode
    } else {
        SceneTemporalMode::SinglePass
    };

    let (anchor, eligible_only) = match effective_mode {
        SceneTemporalMode::CloudFreeComposite { .. } => {
            let eff_anchor = match winning_center_date {
                Some(win) if sign < 0 => win.min(current_date),
                Some(win) => win.max(current_date),
                None => current_date,
            };
            (eff_anchor, true)
        }
        SceneTemporalMode::SinglePass => (current_date, !include_ineligible),
    };

    let is_allowed = |t: &&DiscoveredTick| {
        (!eligible_only || t.eligible) && compare_bound.is_none_or(|bound| bound.allows(t.date))
    };

    if sign < 0 {
        ticks
            .iter()
            .rev()
            .find(|t| t.date < anchor && is_allowed(t))
            .map(|t| t.date)
    } else {
        ticks
            .iter()
            .find(|t| t.date > anchor && is_allowed(t))
            .map(|t| t.date)
    }
}

/// Convenience wrapper around [`resolve_step_acquisition_with_bound`] without
/// a `Compare A <-> B` ordering bound.
#[cfg(test)]
#[expect(
    clippy::too_many_arguments,
    reason = "Forwards all non-compare stepping inputs directly to resolve_step_acquisition_with_bound."
)]
pub(crate) fn resolve_step_acquisition(
    source_kind: TimelineSourceKind,
    mode: SceneTemporalMode,
    current_date: UtcDate,
    winning_center_date: Option<UtcDate>,
    ticks: &[DiscoveredTick],
    archive_bounds: (UtcDate, UtcDate),
    too_coarse: bool,
    direction: i8,
    include_ineligible: bool,
) -> Option<UtcDate> {
    resolve_step_acquisition_with_bound(
        source_kind,
        mode,
        current_date,
        winning_center_date,
        ticks,
        archive_bounds,
        too_coarse,
        direction,
        include_ineligible,
        None,
    )
}
