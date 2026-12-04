//! Pure UTC date math and global [`SceneClock`] temporal state.
//!
//! Keeps temporal synchronization, explicit [`SceneTemporalMode`] provenance
//! (`SinglePass` vs `CloudFreeComposite`), pinned `Epoch A <-> B` comparison
//! timestamps, and `auto_stream_paused` (Metered) state inside the pure,
//! UI/network/C-free `veldmap-core` leaf crate.

use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

/// Return the current UTC wall-clock time in seconds since Unix epoch
/// (`1970-01-01T00:00:00Z`), saturating at `0` before the epoch and `i64::MAX`
/// on overflow.
#[must_use]
pub fn current_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// Seconds in one UTC calendar day (`24 * 60 * 60`).
pub const SECONDS_PER_DAY: i64 = 86_400;

/// Default trailing composite window in days for
/// [`SceneTemporalMode::CloudFreeComposite`].
pub const DEFAULT_COMPOSITE_WINDOW_DAYS: u16 = 14;

/// Minimum supported trailing composite window in days.
pub const MIN_COMPOSITE_WINDOW_DAYS: u16 = 1;

/// Maximum supported trailing composite window in days.
pub const MAX_COMPOSITE_WINDOW_DAYS: u16 = 365;

/// Minimum supported calendar year for ISO date parsing & NASA GIBS clamping.
pub const MIN_UTC_YEAR: i32 = 1970;

/// Maximum supported calendar year for ISO date parsing & NASA GIBS clamping.
pub const MAX_UTC_YEAR: i32 = 2100;

/// Deterministic test/fixture UTC date (`2024-07-01`).
///
/// Gated to tests / `test-support` so production code ALWAYS initializes
/// clocks from [`SceneClock::recent_live`] (`today - 2d`) rather than a
/// hard-coded historical date.
#[cfg(any(test, feature = "test-support"))]
pub const DEFAULT_SCENE_DATE: UtcDate = UtcDate {
    year: 2024,
    month: 7,
    day: 1,
};

/// Return `true` if `year` is a leap year in the proleptic Gregorian calendar.
#[must_use]
pub const fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

/// Return the number of calendar days in `(year, month)` (`1..=12`), or `0`
/// for an invalid month.
#[must_use]
pub const fn days_in_month(year: i32, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Convert a proleptic Gregorian calendar date `(year, month, day)` to signed
/// days since `1970-01-01` (Howard Hinnant's civil-calendar algorithm).
#[must_use]
pub const fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = y.div_euclid(400);
    let yoe = y - era * 400; // [0, 399]
    let m_adj = month + if month > 2 { -3 } else { 9 }; // [0, 11]
    let doy = (153 * m_adj + 2) / 5 + day - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era * 146_097 + doe - 719_468
}

/// Convert signed days since `1970-01-01` back to a proleptic Gregorian
/// `(year, month, day)` tuple (inverse of [`days_from_civil`]).
#[must_use]
pub const fn civil_from_days(days_since_epoch: i64) -> (i32, u8, u8) {
    let z = days_since_epoch + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = mp + if mp < 10 { 3 } else { -9 }; // [1, 12]
    let year = y + if m <= 2 { 1 } else { 0 };
    (year as i32, m as u8, d as u8)
}

/// Calendar date in UTC (`YYYY-MM-DD`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UtcDate {
    year: i32,
    month: u8,
    day: u8,
}

impl UtcDate {
    /// Construct a validated UTC calendar date (`1970..=2100`).
    #[must_use]
    pub const fn new(year: i32, month: u8, day: u8) -> Option<Self> {
        if year < MIN_UTC_YEAR || year > MAX_UTC_YEAR {
            return None;
        }
        let max_day = days_in_month(year, month);
        if max_day == 0 || day < 1 || day > max_day {
            return None;
        }
        Some(Self { year, month, day })
    }

    /// Return today's UTC calendar date derived from [`current_unix_secs`].
    #[must_use]
    pub fn today_utc() -> Self {
        Self::from_unix_secs(current_unix_secs())
    }

    /// Return the 4-digit year (`1970..=2100`).
    #[must_use]
    pub const fn year(self) -> i32 {
        self.year
    }

    /// Return the 1-based month (`1..=12`).
    #[must_use]
    pub const fn month(self) -> u8 {
        self.month
    }

    /// Return the 1-based day of month (`1..=31`).
    #[must_use]
    pub const fn day(self) -> u8 {
        self.day
    }

    /// Parse an ISO-8601 `YYYY-MM-DD` date string (also accepting an RFC-3339
    /// prefix such as `YYYY-MM-DDTHH:MM:SSZ` or `YYYY-MM-DD ...`).
    #[must_use]
    pub fn parse_iso(input: &str) -> Option<Self> {
        let s = input.trim();
        if s.len() < 10 {
            return None;
        }
        let bytes = s.as_bytes();
        if bytes[4] != b'-' || bytes[7] != b'-' {
            return None;
        }
        if !bytes[0..4]
            .iter()
            .chain(&bytes[5..7])
            .chain(&bytes[8..10])
            .all(u8::is_ascii_digit)
        {
            return None;
        }
        if let Some(&next) = bytes.get(10)
            && !matches!(next, b'T' | b't' | b' ')
        {
            return None;
        }
        let year: i32 = s[0..4].parse().ok()?;
        let month: u8 = s[5..7].parse().ok()?;
        let day: u8 = s[8..10].parse().ok()?;
        Self::new(year, month, day)
    }

    /// Format this date as `YYYY-MM-DD`.
    #[must_use]
    pub fn format_iso(self) -> String {
        format!("{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }

    /// Convert a signed Unix timestamp (seconds since `1970-01-01T00:00:00Z`)
    /// into its UTC calendar date, clamping into `[MIN_UTC_YEAR, MAX_UTC_YEAR]`.
    #[must_use]
    pub const fn from_unix_secs(unix_secs: i64) -> Self {
        let min_days = days_from_civil(MIN_UTC_YEAR as i64, 1, 1);
        let max_days = days_from_civil(MAX_UTC_YEAR as i64, 12, 31);
        let raw_days = unix_secs.div_euclid(SECONDS_PER_DAY);
        let clamped_days = if raw_days < min_days {
            min_days
        } else if raw_days > max_days {
            max_days
        } else {
            raw_days
        };
        let (year, month, day) = civil_from_days(clamped_days);
        Self { year, month, day }
    }

    /// Signed calendar days since `1970-01-01`.
    #[must_use]
    pub const fn days_since_epoch(self) -> i64 {
        days_from_civil(self.year as i64, self.month as i64, self.day as i64)
    }

    /// Unix timestamp at `00:00:00Z` on this date.
    #[must_use]
    pub const fn to_unix_secs_start(self) -> i64 {
        self.days_since_epoch() * SECONDS_PER_DAY
    }

    /// Unix timestamp at `12:00:00Z` on this date (canonical midday anchor for
    /// date-only feeds such as NASA GIBS or daily folders).
    #[must_use]
    pub const fn to_unix_secs_noon(self) -> i64 {
        self.to_unix_secs_start() + SECONDS_PER_DAY / 2
    }

    /// Signed day difference `self - other`.
    #[must_use]
    pub const fn days_since(self, other: Self) -> i64 {
        self.days_since_epoch() - other.days_since_epoch()
    }

    /// Shift this date by `delta_days`, clamping to `[1970-01-01, 2100-12-31]`.
    #[must_use]
    pub const fn add_days(self, delta_days: i64) -> Self {
        let min_days = days_from_civil(MIN_UTC_YEAR as i64, 1, 1);
        let max_days = days_from_civil(MAX_UTC_YEAR as i64, 12, 31);
        let shifted = self.days_since_epoch().saturating_add(delta_days);
        let clamped = if shifted < min_days {
            min_days
        } else if shifted > max_days {
            max_days
        } else {
            shifted
        };
        let (year, month, day) = civil_from_days(clamped);
        Self { year, month, day }
    }
}

impl fmt::Display for UtcDate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

/// Explicit temporal provenance mode for [`SceneClock`].
///
/// Keeping `SinglePass` distinct from `CloudFreeComposite` ensures multi-day
/// visual composites never silently contaminate single-date scientific/agronomy
/// analytics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SceneTemporalMode {
    /// Render and inspect a single acquisition pass nearest to the active time.
    #[default]
    SinglePass,
    /// Composite cloud-free pixels over a trailing `[t - window_days, t]` range.
    CloudFreeComposite { window_days: u16 },
}

impl SceneTemporalMode {
    /// Construct a sanitized [`Self::CloudFreeComposite`] with `window_days`
    /// clamped into `[MIN_COMPOSITE_WINDOW_DAYS, MAX_COMPOSITE_WINDOW_DAYS]`.
    #[must_use]
    pub const fn cloud_free_composite(window_days: u16) -> Self {
        let clamped = if window_days < MIN_COMPOSITE_WINDOW_DAYS {
            MIN_COMPOSITE_WINDOW_DAYS
        } else if window_days > MAX_COMPOSITE_WINDOW_DAYS {
            MAX_COMPOSITE_WINDOW_DAYS
        } else {
            window_days
        };
        Self::CloudFreeComposite {
            window_days: clamped,
        }
    }

    /// Return `true` when operating in [`Self::SinglePass`] mode.
    #[must_use]
    pub const fn is_single_pass(self) -> bool {
        matches!(self, Self::SinglePass)
    }

    /// Return the trailing composite window in days when in
    /// [`Self::CloudFreeComposite`] mode.
    #[must_use]
    pub const fn window_days(self) -> Option<u16> {
        match self {
            Self::SinglePass => None,
            Self::CloudFreeComposite { window_days } => Some(window_days),
        }
    }
}

/// Pinned two-epoch comparison anchor (`Epoch A <-> Epoch B`) on [`SceneClock`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SceneEpochComparison {
    /// Reference / "before" epoch (Epoch A) UTC timestamp in seconds.
    pub epoch_a_unix_secs: i64,
    /// Target / "after" epoch (Epoch B) UTC timestamp in seconds.
    pub epoch_b_unix_secs: i64,
}

impl SceneEpochComparison {
    /// Construct a comparison pair from two UTC timestamps in seconds.
    #[must_use]
    pub const fn new(epoch_a_unix_secs: i64, epoch_b_unix_secs: i64) -> Self {
        Self {
            epoch_a_unix_secs,
            epoch_b_unix_secs,
        }
    }

    /// Construct a comparison pair from two UTC calendar dates (noon UTC).
    #[must_use]
    pub const fn from_dates(epoch_a: UtcDate, epoch_b: UtcDate) -> Self {
        Self {
            epoch_a_unix_secs: epoch_a.to_unix_secs_noon(),
            epoch_b_unix_secs: epoch_b.to_unix_secs_noon(),
        }
    }

    /// Return Epoch A's UTC calendar date.
    #[must_use]
    pub const fn epoch_a_date(self) -> UtcDate {
        UtcDate::from_unix_secs(self.epoch_a_unix_secs)
    }

    /// Return Epoch B's UTC calendar date.
    #[must_use]
    pub const fn epoch_b_date(self) -> UtcDate {
        UtcDate::from_unix_secs(self.epoch_b_unix_secs)
    }

    /// Swap Epoch A and Epoch B in place.
    pub const fn swap(&mut self) {
        std::mem::swap(&mut self.epoch_a_unix_secs, &mut self.epoch_b_unix_secs);
    }
}

/// Global temporal clock synchronizing dated basemaps (`NASA GIBS {time}`),
/// dated local/STAC timelines, and live `CatalogMosaic` streams.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SceneClock {
    active_unix_secs: i64,
    mode: SceneTemporalMode,
    comparison: Option<SceneEpochComparison>,
    auto_stream_paused: bool,
}

impl Default for SceneClock {
    fn default() -> Self {
        Self::recent_live()
    }
}

impl SceneClock {
    /// Construct a [`SceneClock`] anchored at `12:00:00Z` on `date`.
    #[must_use]
    pub const fn from_utc_date(date: UtcDate) -> Self {
        Self {
            active_unix_secs: date.to_unix_secs_noon(),
            mode: SceneTemporalMode::SinglePass,
            comparison: None,
            auto_stream_paused: false,
        }
    }

    /// Construct a [`SceneClock`] from an ISO `YYYY-MM-DD` date string.
    #[must_use]
    pub fn from_iso_date(date: &str) -> Option<Self> {
        UtcDate::parse_iso(date).map(Self::from_utc_date)
    }

    /// Construct a fresh interactive [`SceneClock`] anchored two UTC days
    /// behind today (`today - 2d`, safe for NASA GIBS VIIRS and Sentinel-2 L2A
    /// ingestion latency) with a 14-day [`SceneTemporalMode::CloudFreeComposite`]
    /// so brand-new users immediately see continuous cloud-free satellite
    /// imagery.
    #[must_use]
    pub fn recent_live() -> Self {
        Self::recent_live_from_unix_secs(current_unix_secs())
    }

    /// Deterministic constructor backing [`Self::recent_live`] for testing.
    #[must_use]
    pub const fn recent_live_from_unix_secs(now_unix_secs: i64) -> Self {
        let date = UtcDate::from_unix_secs(now_unix_secs).add_days(-2);
        Self {
            active_unix_secs: date.to_unix_secs_noon(),
            mode: SceneTemporalMode::CloudFreeComposite {
                window_days: DEFAULT_COMPOSITE_WINDOW_DAYS,
            },
            comparison: None,
            auto_stream_paused: false,
        }
    }

    /// Active UTC timestamp in seconds since `1970-01-01T00:00:00Z`.
    #[must_use]
    pub const fn active_unix_secs(&self) -> i64 {
        self.active_unix_secs
    }

    /// Active UTC calendar date derived from [`Self::active_unix_secs`].
    #[must_use]
    pub const fn active_date(&self) -> UtcDate {
        UtcDate::from_unix_secs(self.active_unix_secs)
    }

    /// Active UTC calendar date formatted as `YYYY-MM-DD`.
    #[must_use]
    pub fn active_date_iso(&self) -> String {
        self.active_date().format_iso()
    }

    /// Update the active UTC timestamp (clamped into `[1970-01-01, 2100-12-31]`).
    /// Returns `true` if the timestamp changed.
    pub fn set_active_unix_secs(&mut self, unix_secs: i64) -> bool {
        let min_secs = days_from_civil(MIN_UTC_YEAR as i64, 1, 1) * SECONDS_PER_DAY;
        let max_secs =
            days_from_civil(MAX_UTC_YEAR as i64, 12, 31) * SECONDS_PER_DAY + (SECONDS_PER_DAY - 1);
        let clamped = unix_secs.clamp(min_secs, max_secs);
        if self.active_unix_secs == clamped {
            return false;
        }
        self.active_unix_secs = clamped;
        true
    }

    /// Set the active timestamp to `12:00:00Z` on `date`. Returns `true` if
    /// the active timestamp changed.
    pub fn set_active_date(&mut self, date: UtcDate) -> bool {
        self.set_active_unix_secs(date.to_unix_secs_noon())
    }

    /// Shift the active UTC date by `delta_days` (snapping to `12:00:00Z`).
    /// Returns `true` if the active date changed.
    pub fn step_days(&mut self, delta_days: i64) -> bool {
        let next = self.active_date().add_days(delta_days);
        self.set_active_date(next)
    }

    /// Active temporal provenance mode (`SinglePass` vs `CloudFreeComposite`).
    #[must_use]
    pub const fn mode(&self) -> SceneTemporalMode {
        self.mode
    }

    /// Set the temporal provenance mode, sanitizing composite window bounds.
    /// Returns `true` if the mode changed.
    pub fn set_mode(&mut self, mode: SceneTemporalMode) -> bool {
        let sanitized = match mode {
            SceneTemporalMode::SinglePass => SceneTemporalMode::SinglePass,
            SceneTemporalMode::CloudFreeComposite { window_days } => {
                SceneTemporalMode::cloud_free_composite(window_days)
            }
        };
        if self.mode == sanitized {
            return false;
        }
        self.mode = sanitized;
        true
    }

    /// Pinned `Epoch A <-> Epoch B` comparison state, if active.
    #[must_use]
    pub const fn comparison(&self) -> Option<SceneEpochComparison> {
        self.comparison
    }

    /// Pin an `Epoch A <-> Epoch B` comparison pair. Returns `true` if the
    /// comparison state changed.
    pub fn pin_comparison(&mut self, comparison: SceneEpochComparison) -> bool {
        let next = Some(comparison);
        if self.comparison == next {
            return false;
        }
        self.comparison = next;
        true
    }

    /// Clear any active `Epoch A <-> Epoch B` comparison pin. Returns `true`
    /// if a comparison was cleared.
    pub fn clear_comparison(&mut self) -> bool {
        self.comparison.take().is_some()
    }

    /// Swap pinned Epoch A and Epoch B timestamps. Returns `true` if an active
    /// comparison had distinct timestamps and was swapped.
    pub fn swap_comparison(&mut self) -> bool {
        let Some(comp) = &mut self.comparison else {
            return false;
        };
        if comp.epoch_a_unix_secs == comp.epoch_b_unix_secs {
            return false;
        }
        comp.swap();
        true
    }

    /// Return `true` when background live streaming is paused (`Pause / Metered`).
    #[must_use]
    pub const fn auto_stream_paused(&self) -> bool {
        self.auto_stream_paused
    }

    /// Toggle the ephemeral `Pause / Metered` auto-stream flag. Returns `true`
    /// if the state changed.
    pub fn set_auto_stream_paused(&mut self, paused: bool) -> bool {
        if self.auto_stream_paused == paused {
            return false;
        }
        self.auto_stream_paused = paused;
        true
    }
}

/// Find the index in `dates` closest to `target`.
///
/// Entries with `None` (undated scenes) are ignored. Ties in absolute day
/// distance deterministically prefer the date on-or-before `target` (`d <= target`)
/// and then the earlier slice index.
#[must_use]
pub fn nearest_date_index(target: UtcDate, dates: &[Option<UtcDate>]) -> Option<usize> {
    let target_days = target.days_since_epoch();
    dates
        .iter()
        .enumerate()
        .filter_map(|(idx, opt)| opt.map(|d| (idx, d.days_since_epoch())))
        .min_by_key(|&(idx, days)| {
            let abs_diff = (days - target_days).unsigned_abs();
            let is_after = u8::from(days > target_days);
            (abs_diff, is_after, idx)
        })
        .map(|(idx, _)| idx)
}

#[cfg(test)]
#[path = "clock_tests.rs"]
mod tests;
