//! STAC catalog search controller (`StacSession`), canonical AOI geometry
//! ownership, origin-aware COG auth & `401`/`403` item-refresh resolution,
//! MGRS-tile `Timeline` grouping (`timeline.rs`), cached UI view DTOs
//! (including 1-click STAC Scene Recipes), and redacted URL formatting.
//!
//! Kept outside `ui/` so UI panels stay strictly presentation-only and free of
//! direct `veldmap-net` dependencies.

mod aoi;
mod auth;
mod catalog_cache;
mod pagination;
mod requests;
mod session;
mod timeline;
mod types;
mod views;

use std::fmt;

use veldmap_core::geo::FootprintBounds;
use veldmap_net::sanitize_url_for_display;
use veldmap_raster::ExternalBandMeta;

use crate::layers::BandMathPreset;
pub(crate) use crate::layers::StacCogAuthMode;

pub(crate) use auth::{
    AuthTrust, build_stac_item_refresh_policy, resolve_persisted_cog_auth,
    sanitize_imported_auth_mode,
};
pub(crate) use catalog_cache::SqliteCatalogCacheStore;
pub(crate) use session::StacSession;
pub(crate) use timeline::{StacTimelineGroupView, StacTimelineMode};
pub(crate) use types::{StacCatalogPreset, StacProfileView, StacSearchRequest, StacSortOption};

/// Extract the leading `YYYY-MM-DD` date prefix from an RFC 3339 timestamp.
pub(super) fn short_iso_date(datetime: &str) -> &str {
    datetime.split('T').next().unwrap_or(datetime)
}

/// URL string wrapper whose [`fmt::Debug`] implementation delegates to
/// [`veldmap_net::sanitize_url_for_display`] so userinfo and query tokens
/// (such as SAS signatures) can never leak through derived `Debug` output.
#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct RedactedUrl(String);

impl RedactedUrl {
    pub(crate) fn new(url: impl Into<String>) -> Self {
        Self(url.into())
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn as_mut_string(&mut self) -> &mut String {
        &mut self.0
    }

    pub(crate) fn into_inner(self) -> String {
        self.0
    }
}

impl fmt::Debug for RedactedUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&sanitize_url_for_display(&self.0), f)
    }
}

/// Opaque single-COG streaming request payload handed from `ui::stac` back to
/// `VeldmapApp`, keeping `veldmap_raster::ExternalBandMeta` out of `ui/`.
#[derive(Clone, Debug)]
pub(crate) struct StacCogStreamSpec {
    pub(crate) url: RedactedUrl,
    pub(crate) title: String,
    pub(crate) auth_mode: StacCogAuthMode,
    pub(crate) external_bands: Vec<ExternalBandMeta>,
    pub(crate) is_scl: bool,
    pub(crate) stac_item_href: Option<String>,
    pub(crate) asset_key: Option<String>,
}

impl StacCogStreamSpec {
    pub(crate) fn direct(url: RedactedUrl, title: String, auth_mode: StacCogAuthMode) -> Self {
        Self {
            url,
            title,
            auth_mode,
            external_bands: Vec::new(),
            is_scl: false,
            stac_item_href: None,
            asset_key: None,
        }
    }
}

/// UI-facing view of a built-in zero-auth COG sample scene.
#[derive(Clone, Debug)]
pub(crate) struct SampleSceneView {
    pub(crate) title: &'static str,
    pub(crate) description: &'static str,
    pub(crate) cog_url: &'static str,
    pub(crate) external_bands: Vec<ExternalBandMeta>,
}

impl SampleSceneView {
    pub(crate) fn to_stream_spec(&self) -> StacCogStreamSpec {
        StacCogStreamSpec {
            url: RedactedUrl::new(self.cog_url),
            title: self.title.to_owned(),
            auth_mode: StacCogAuthMode::None,
            external_bands: self.external_bands.clone(),
            is_scl: false,
            stac_item_href: None,
            asset_key: None,
        }
    }
}

/// UI-facing view of one constituent COG asset in a 1-click STAC Band Math
/// scene recipe.
#[derive(Clone, Debug)]
pub(crate) struct StacRecipeAssetView {
    pub(crate) label: String,
    pub(crate) href: RedactedUrl,
    pub(crate) external_bands: Vec<ExternalBandMeta>,
    pub(crate) stac_item_href: Option<String>,
    pub(crate) asset_key: Option<String>,
}

/// UI-facing view of one 1-click STAC Scene Recipe (`True Color`, `NDVI + SCL`,
/// `NDWI + SCL`, `False Color NIR`, `SWIR`).
#[derive(Clone, Debug)]
pub(crate) struct StacRecipeView {
    pub(crate) preset: BandMathPreset,
    pub(crate) button_label: String,
    pub(crate) tooltip: String,
    pub(crate) bands: Vec<StacRecipeAssetView>,
    pub(crate) scl: Option<StacRecipeAssetView>,
}

/// UI-facing view of a built-in zero-auth multi-band sample scene recipe.
#[derive(Clone, Debug)]
pub(crate) struct SampleRecipeView {
    pub(crate) title: &'static str,
    pub(crate) description: &'static str,
    pub(crate) preset: BandMathPreset,
    pub(crate) bands: Vec<StacRecipeAssetView>,
    pub(crate) scl: Option<StacRecipeAssetView>,
}

/// UI-facing view of a single HTTP(S) COG asset on a STAC search result item.
#[derive(Clone, Debug)]
pub(crate) struct StacCogAssetView {
    pub(crate) key: String,
    pub(crate) title: Option<String>,
    pub(crate) href: RedactedUrl,
    pub(crate) gsd: Option<f64>,
    pub(crate) external_bands: Vec<ExternalBandMeta>,
    pub(crate) is_scl: bool,
}

impl StacCogAssetView {
    pub(crate) fn to_stream_spec(
        &self,
        title: String,
        auth_mode: StacCogAuthMode,
        stac_item_href: Option<String>,
    ) -> StacCogStreamSpec {
        StacCogStreamSpec {
            url: self.href.clone(),
            title,
            auth_mode,
            external_bands: self.external_bands.clone(),
            is_scl: self.is_scl,
            stac_item_href,
            asset_key: Some(self.key.clone()),
        }
    }
}

/// Cached UI-facing view of a STAC search result item, rebuilt only when search
/// results change so 60–120 Hz frames borrow `&[StacItemView]` with zero
/// per-frame allocations or geometry scans.
#[derive(Clone, Debug)]
pub(crate) struct StacItemView {
    pub(crate) id: String,
    pub(crate) self_href: Option<String>,
    pub(crate) meta_line: Option<String>,
    pub(crate) platform: Option<String>,
    pub(crate) processing_level: Option<String>,
    pub(crate) is_surface_reflectance: bool,
    pub(crate) preferred_cog: Option<StacCogAssetView>,
    pub(crate) recipes: Vec<StacRecipeView>,
    pub(crate) cog_assets: Vec<StacCogAssetView>,
    pub(crate) zoom_bounds: Option<FootprintBounds>,
}

/// Borrowed read-only snapshot of STAC session and catalog configuration state
/// passed into `ui::stac` so UI panels never depend on [`StacSession`],
/// `AppSettings`, or `veldmap-net`.
#[derive(Clone, Debug)]
pub(crate) struct StacViewSnapshot<'a> {
    pub(crate) is_searching: bool,
    pub(crate) is_loading_more: bool,
    pub(crate) can_load_more: bool,
    pub(crate) reached_page_cap: bool,
    pub(crate) has_aoi: bool,
    pub(crate) aoi_bbox: Option<[f64; 4]>,
    pub(crate) aoi_label: Option<&'a str>,
    pub(crate) last_error: Option<&'a str>,
    pub(crate) matched: Option<u64>,
    pub(crate) selected_idx: Option<usize>,
    pub(crate) hovered_idx: Option<usize>,
    pub(crate) items: &'a [StacItemView],
    pub(crate) timeline_groups: &'a [StacTimelineGroupView],
    pub(crate) sample_scenes: &'static [SampleSceneView],
    pub(crate) sample_recipes: &'static [SampleRecipeView],
    pub(crate) custom_profiles: Vec<StacProfileView>,
}

/// Convert days since Unix epoch (`1970-01-01`) into proleptic Gregorian
/// `(year, month, day)` using Howard Hinnant's exact civil-from-days algorithm.
fn civil_from_unix_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}

/// Build a rolling last-`window_days` UTC ISO-8601 STAC datetime interval from
/// `now` (clamping `window_days` to at least `1` day).
pub(crate) fn rolling_days_utc_interval(now: std::time::SystemTime, window_days: i64) -> String {
    const SECS_PER_DAY: u64 = 86_400;
    let end_days = now
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| (d.as_secs() / SECS_PER_DAY) as i64)
        .unwrap_or(20_000);
    let start_days = end_days.saturating_sub(window_days.max(1));
    let (sy, sm, sd) = civil_from_unix_days(start_days);
    let (ey, em, ed) = civil_from_unix_days(end_days);
    format!("{sy:04}-{sm:02}-{sd:02}T00:00:00Z/{ey:04}-{em:02}-{ed:02}T23:59:59Z")
}

#[cfg(test)]
#[path = "stac_tests.rs"]
mod tests;
