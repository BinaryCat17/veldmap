//! 5-Tier Local-First Omnibar orchestration ([`OmnibarController`] and
//! [`GeocoderController`]), strictly outside presentation-only `ui/`.
//!
//! Tiers 1–4 execute synchronously in `< 1 ms` with **zero HTTP** requests:
//! 1. Coordinates / MGRS (`veldmap_core::geo::parse_location`)
//! 2. Camera Bookmarks
//! 3. Loaded Vector Parcel / Field IDs (`FeatureTable` / `rstar`)
//! 4. Offline `.bin.zst` Gazetteer (`veldmap_storage::GazetteerIndex::builtin`)
//!
//! Tier 5 (Nominatim `format=jsonv2` online geocoding) is strictly opt-in,
//! Enter-only (zero autocomplete), hard-blocked in Offline Mode, and managed
//! by [`GeocoderController`] inside `SceneState`.

mod geocoder;
pub(crate) mod types;

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::Path;

use veldmap_core::geo::{LocationKind, parse_location};
use veldmap_storage::{GazetteerIndex, GazetteerKind};

use crate::format;
use crate::storage::session::CameraBookmark;
use crate::vectors::VectorManager;

pub(crate) use geocoder::GeocoderController;
#[cfg(test)]
pub(crate) use geocoder::geocoder_attribution_for_url;
#[cfg(test)]
pub(crate) use types::OnlineGeocodeStatus;
pub(crate) use types::{OmnibarSuggestion, OmnibarTarget, OmnibarTier};

/// Maximum fly-to camera altitude in metres when selecting a city, town,
/// landmark, or local place from the Omnibar (`22 km` lands comfortably inside
/// 10 m Sentinel-2 streaming altitude).
pub(crate) const CITY_PLACE_MAX_FLY_TO_HEIGHT_M: f64 = 22_000.0;

const MAX_TIER2_BOOKMARKS: usize = 4;
const MAX_TIER3_VECTOR_FEATURES: usize = 5;
const MAX_TIER4_GAZETTEER_PLACES: usize = 6;
const MAX_LOCAL_SUGGESTIONS: usize = 12;

/// Local-first Omnibar ranking & memoization controller owned by `VeldmapApp`.
///
/// Recomputes local Tiers 1–4 strictly when the query or underlying local
/// sources change (zero per-frame rescans and zero network traffic).
pub(crate) struct OmnibarController {
    gazetteer_override: Option<GazetteerIndex>,
    cached_query: String,
    cached_fingerprint: u64,
    cached_local: Vec<OmnibarSuggestion>,
}

impl Default for OmnibarController {
    fn default() -> Self {
        Self::new()
    }
}

impl OmnibarController {
    /// Construct a fresh [`OmnibarController`] using the bundled offline
    /// Natural Earth 1:10m gazetteer.
    pub(crate) fn new() -> Self {
        Self {
            gazetteer_override: None,
            cached_query: String::new(),
            cached_fingerprint: 0,
            cached_local: Vec::new(),
        }
    }

    /// Construct an [`OmnibarController`] loading an optional user-dir
    /// `gazetteer.bin.zst` override when present on disk.
    pub(crate) fn with_override_path(override_path: &Path) -> Self {
        Self {
            gazetteer_override: GazetteerIndex::load_override_if_present(override_path),
            cached_query: String::new(),
            cached_fingerprint: 0,
            cached_local: Vec::new(),
        }
    }

    fn active_gazetteer(&self) -> &GazetteerIndex {
        self.gazetteer_override
            .as_ref()
            .unwrap_or_else(|| GazetteerIndex::builtin())
    }

    /// Entry count of the active offline gazetteer (user override or bundled
    /// Natural Earth 1:10m asset).
    pub(crate) fn gazetteer_count(&self) -> usize {
        self.active_gazetteer().len()
    }

    /// Recompute (or serve memoized) local Tiers 1–4 suggestions for `query`
    /// in `< 1 ms` with **zero HTTP requests**. When `query` is empty, surfaces
    /// saved camera bookmarks as zero-query quick-jump suggestions.
    pub(crate) fn update_local(
        &mut self,
        query: &str,
        bookmarks: &[CameraBookmark],
        vectors: &VectorManager,
    ) -> &[OmnibarSuggestion] {
        let trimmed = query.trim();
        let fp = fingerprint_local_sources(bookmarks, vectors.content_rev());
        if self.cached_query == trimmed && self.cached_fingerprint == fp {
            return &self.cached_local;
        }

        let local = if trimmed.is_empty() {
            bookmarks
                .iter()
                .take(MAX_LOCAL_SUGGESTIONS)
                .map(bookmark_to_suggestion)
                .collect()
        } else {
            let gazetteer = self.active_gazetteer();
            compute_local_suggestions(trimmed, bookmarks, vectors, gazetteer)
        };
        self.cached_query.clear();
        self.cached_query.push_str(trimmed);
        self.cached_fingerprint = fp;
        self.cached_local = local;
        &self.cached_local
    }

    /// Return the combined 5-tier suggestion slice (local Tiers 1–4 followed by
    /// any matching Enter-only Tier 5 online results).
    pub(crate) fn merged_suggestions(
        &self,
        online_results: &[OmnibarSuggestion],
    ) -> Vec<OmnibarSuggestion> {
        let mut merged = Vec::with_capacity(self.cached_local.len() + online_results.len());
        merged.extend(self.cached_local.iter().cloned());
        merged.extend(online_results.iter().cloned());
        merged
    }
}

fn fingerprint_local_sources(bookmarks: &[CameraBookmark], vector_rev: u64) -> u64 {
    let mut hasher = DefaultHasher::new();
    vector_rev.hash(&mut hasher);
    bookmarks.len().hash(&mut hasher);
    for bm in bookmarks {
        bm.name.hash(&mut hasher);
        bm.pose.lat_deg.to_bits().hash(&mut hasher);
        bm.pose.lon_deg.to_bits().hash(&mut hasher);
    }
    hasher.finish()
}

fn bookmark_to_suggestion(bm: &CameraBookmark) -> OmnibarSuggestion {
    let subtitle = format!(
        "Camera Bookmark · {}",
        format::format_lat_lon(bm.pose.lat_deg, bm.pose.lon_deg)
    );
    OmnibarSuggestion {
        tier: OmnibarTier::Bookmark,
        title: bm.name.clone(),
        subtitle,
        target: OmnibarTarget::Bookmark(bm.clone()),
    }
}

/// Pure 4-tier local suggestion ranker (exposed internally for deterministic
/// unit testing with custom [`GazetteerIndex`] fixtures).
pub(crate) fn compute_local_suggestions(
    query: &str,
    bookmarks: &[CameraBookmark],
    vectors: &VectorManager,
    gazetteer: &GazetteerIndex,
) -> Vec<OmnibarSuggestion> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::with_capacity(MAX_LOCAL_SUGGESTIONS);

    // Tier 1: Coordinates / MGRS (`parse_location`).
    if let Ok(loc) = parse_location(trimmed) {
        let coords_text = format::format_lat_lon(loc.lat_deg, loc.lon_deg);
        let (title, subtitle) = match loc.kind {
            LocationKind::Mgrs => (
                format!("MGRS {}", trimmed.to_ascii_uppercase()),
                format!("MGRS Grid · {coords_text}"),
            ),
            LocationKind::DecimalDegrees => (coords_text, "Decimal Degrees (WGS84)".to_owned()),
            LocationKind::DegreesMinutesSeconds => {
                (coords_text, "DMS Coordinates (WGS84)".to_owned())
            }
        };
        out.push(OmnibarSuggestion {
            tier: OmnibarTier::Coordinates,
            title,
            subtitle,
            target: OmnibarTarget::Location(loc),
        });
    }

    // Tier 2: Camera Bookmarks.
    let needle = trimmed.to_lowercase();
    let mut tier2: Vec<(u8, String, OmnibarSuggestion)> = Vec::new();

    for bm in bookmarks {
        if let Some(rank) = match_text_rank(&bm.name, &needle) {
            tier2.push((rank, bm.name.clone(), bookmark_to_suggestion(bm)));
        }
    }

    tier2.sort_by(|a, b| (a.0, a.1.as_str()).cmp(&(b.0, b.1.as_str())));
    for (_, _, suggestion) in tier2.into_iter().take(MAX_TIER2_BOOKMARKS) {
        if out.len() >= MAX_LOCAL_SUGGESTIONS {
            return out;
        }
        out.push(suggestion);
    }

    // Tier 3: Loaded Vector Parcel / Field IDs (via `FeatureTable` / `rstar`).
    for hit in vectors.search_features(trimmed, MAX_TIER3_VECTOR_FEATURES) {
        if out.len() >= MAX_LOCAL_SUGGESTIONS {
            return out;
        }
        let title = hit
            .feature_name
            .clone()
            .unwrap_or_else(|| hit.feature_id.clone());
        let subtitle = match hit.matched_detail {
            Some(detail) => format!("{} · ID {} · {detail}", hit.layer_name, hit.feature_id),
            None if hit.feature_name.is_some() => {
                format!("{} · ID {}", hit.layer_name, hit.feature_id)
            }
            None => hit.layer_name,
        };
        out.push(OmnibarSuggestion {
            tier: OmnibarTier::VectorFeature,
            title,
            subtitle,
            target: OmnibarTarget::VectorFeature {
                feature_ref: hit.feature_ref,
                bounds: hit.bounds,
            },
        });
    }

    // Tier 4: Offline `.bin.zst` Gazetteer (`veldmap-storage`).
    for gm in gazetteer.search(trimmed, MAX_TIER4_GAZETTEER_PLACES) {
        if out.len() >= MAX_LOCAL_SUGGESTIONS {
            return out;
        }
        let e = gm.entry;
        let mut sub_parts = Vec::with_capacity(4);
        let formatted_alt = format_gazetteer_alt_names(&e.alt_name, &e.name, trimmed);
        let has_alt = formatted_alt.is_some();
        if let Some(alt) = formatted_alt {
            sub_parts.push(alt);
        }
        if let Some(cc) = e.country_code_str() {
            sub_parts.push(cc.to_owned());
        }
        if !has_alt || e.kind != GazetteerKind::City {
            sub_parts.push(e.kind.label().to_owned());
        }
        sub_parts.push(format::format_lat_lon_compact(e.lat_deg, e.lon_deg));
        let max_height_m = match e.kind {
            GazetteerKind::Country | GazetteerKind::Region => None,
            GazetteerKind::City
            | GazetteerKind::Town
            | GazetteerKind::Landmark
            | GazetteerKind::Water => Some(CITY_PLACE_MAX_FLY_TO_HEIGHT_M),
        };
        out.push(OmnibarSuggestion {
            tier: OmnibarTier::OfflineGazetteer,
            title: e.name.clone(),
            subtitle: sub_parts.join(" · "),
            target: OmnibarTarget::Coordinates {
                lat_deg: e.lat_deg,
                lon_deg: e.lon_deg,
                radius_deg: e.radius_deg,
                max_height_m,
                label: e.name.clone(),
            },
        });
    }

    out
}

fn is_latin_char(c: char) -> bool {
    let cp = u32::from(c);
    c.is_ascii_alphabetic() || (0x00C0..=0x024F).contains(&cp) || (0x1E00..=0x1EFF).contains(&cp)
}

fn is_latin_text(s: &str) -> bool {
    let mut has_alpha = false;
    for c in s.chars() {
        if c.is_alphabetic() {
            has_alpha = true;
            if !is_latin_char(c) {
                return false;
            }
        }
    }
    has_alpha
}

fn is_redundant_prefix_alias(alias_lower: &str, primary_lower: &str) -> bool {
    if alias_lower == primary_lower {
        return true;
    }
    if let Some(rest) = primary_lower.strip_prefix(alias_lower) {
        return rest
            .chars()
            .next()
            .is_some_and(|c| matches!(c, ' ' | '-' | '–' | '—' | ',' | '/'));
    }
    false
}

/// Format offline gazetteer alternate names for the Omnibar subtitle:
/// - Deduplicates aliases and suppresses redundant copies or word-prefixes of
///   `primary_name` (so `"Rostov-on-Don"` shows `"Rostov-na-Donu"` rather than
///   `"Rostov, Rostov-na-Donu"`).
/// - Emits at most one concise alias so coordinates (`E`/`W`) stay visible on
///   standard Omnibar widths.
/// - When `query` is Latin-script (e.g. `"Zurich"`), suppresses non-Latin
///   aliases (such as Cyrillic) and ranks query-matching Latin aliases first.
/// - When `query` uses a non-Latin script, ranks query-matching aliases first.
pub(crate) fn format_gazetteer_alt_names(
    alt_name: &str,
    primary_name: &str,
    query: &str,
) -> Option<String> {
    let raw = alt_name.trim();
    if raw.is_empty() {
        return None;
    }
    let primary_lower = primary_name.trim().to_lowercase();
    let query_lower = query.trim().to_lowercase();
    let query_is_latin = is_latin_text(query);

    let mut seen: Vec<String> = Vec::new();
    let mut candidates: Vec<(u8, usize, &str)> = Vec::new();
    for (idx, token) in raw.split([';', ',']).enumerate() {
        let trimmed = token.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_lowercase();
        if is_redundant_prefix_alias(&lower, &primary_lower) || seen.iter().any(|s| s == &lower) {
            continue;
        }
        let alias_is_latin = is_latin_text(trimmed);
        let matches_query = !query_lower.is_empty() && lower.contains(&query_lower);
        if query_is_latin && !alias_is_latin {
            continue;
        }
        seen.push(lower);
        let rank = match (matches_query, alias_is_latin) {
            (true, true) => 0,
            (true, false) => 1,
            (false, true) => 2,
            (false, false) => 3,
        };
        candidates.push((rank, idx, trimmed));
    }

    if candidates.is_empty() {
        return None;
    }
    candidates.sort_by_key(|&(rank, idx, _)| (rank, idx));
    candidates.into_iter().next().map(|(_, _, s)| s.to_owned())
}

fn match_text_rank(candidate: &str, needle_lower: &str) -> Option<u8> {
    let lower = candidate.trim().to_lowercase();
    if lower.is_empty() {
        return None;
    }
    if lower == needle_lower {
        Some(0)
    } else if lower.starts_with(needle_lower) {
        Some(1)
    } else if lower
        .split(|c: char| !c.is_alphanumeric())
        .any(|w| w.starts_with(needle_lower))
    {
        Some(2)
    } else if lower.contains(needle_lower) {
        Some(3)
    } else {
        None
    }
}

#[cfg(test)]
#[path = "omnibar_tests.rs"]
mod tests;
