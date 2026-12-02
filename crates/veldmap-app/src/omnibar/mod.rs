//! 5-Tier Local-First Omnibar orchestration ([`OmnibarController`] and
//! [`GeocoderController`]), strictly outside presentation-only `ui/`.
//!
//! Tiers 1–4 execute synchronously in `< 1 ms` with **zero HTTP** requests:
//! 1. Coordinates / MGRS (`veldmap_core::geo::parse_location`)
//! 2. Saved Sites & Camera Bookmarks (including curated starter Sites)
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
use veldmap_storage::GazetteerIndex;

use crate::format;
use crate::storage::session::CameraBookmark;
use crate::storage::sites::{SavedSite, builtin_starter_sites};
use crate::vectors::VectorManager;

pub(crate) use geocoder::GeocoderController;
#[cfg(test)]
pub(crate) use geocoder::geocoder_attribution_for_url;
#[cfg(test)]
pub(crate) use types::OnlineGeocodeStatus;
pub(crate) use types::{OmnibarSuggestion, OmnibarTarget, OmnibarTier};

const MAX_TIER2_SITES_BOOKMARKS: usize = 4;
const MAX_TIER3_VECTOR_FEATURES: usize = 5;
const MAX_TIER4_GAZETTEER_PLACES: usize = 6;
const MAX_LOCAL_SUGGESTIONS: usize = 12;

/// Local-first Omnibar ranking & memoization controller owned by `VeldmapApp`.
///
/// Recomputes local Tiers 1–4 strictly when the query or underlying local
/// sources change (zero per-frame rescans and zero network traffic).
pub(crate) struct OmnibarController {
    starter_sites: Vec<SavedSite>,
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
    /// Construct a fresh [`OmnibarController`] pre-loading the curated starter
    /// Site metadata once so keystroke autocomplete never allocates starter
    /// `FeatureTable`s.
    pub(crate) fn new() -> Self {
        Self {
            starter_sites: builtin_starter_sites(),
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
            starter_sites: builtin_starter_sites(),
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
    /// in `< 1 ms` with **zero HTTP requests**.
    pub(crate) fn update_local(
        &mut self,
        query: &str,
        saved_sites: &[SavedSite],
        bookmarks: &[CameraBookmark],
        vectors: &VectorManager,
    ) -> &[OmnibarSuggestion] {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            self.cached_query.clear();
            self.cached_local.clear();
            return &self.cached_local;
        }
        let fp = fingerprint_local_sources(saved_sites, bookmarks, vectors.content_rev());
        if self.cached_query == trimmed && self.cached_fingerprint == fp {
            return &self.cached_local;
        }

        let gazetteer = self.active_gazetteer();
        let local = compute_local_suggestions(
            trimmed,
            &self.starter_sites,
            saved_sites,
            bookmarks,
            vectors,
            gazetteer,
        );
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

fn fingerprint_local_sources(
    saved_sites: &[SavedSite],
    bookmarks: &[CameraBookmark],
    vector_rev: u64,
) -> u64 {
    let mut hasher = DefaultHasher::new();
    vector_rev.hash(&mut hasher);
    saved_sites.len().hash(&mut hasher);
    for site in saved_sites {
        site.id.hash(&mut hasher);
        site.name.hash(&mut hasher);
        site.description.hash(&mut hasher);
    }
    bookmarks.len().hash(&mut hasher);
    for bm in bookmarks {
        bm.name.hash(&mut hasher);
        bm.pose.lat_deg.to_bits().hash(&mut hasher);
        bm.pose.lon_deg.to_bits().hash(&mut hasher);
    }
    hasher.finish()
}

/// Pure 4-tier local suggestion ranker (exposed internally for deterministic
/// unit testing with custom [`GazetteerIndex`] fixtures).
pub(crate) fn compute_local_suggestions(
    query: &str,
    starter_sites: &[SavedSite],
    saved_sites: &[SavedSite],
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

    // Tier 2: Saved Sites, Starter Sites & Camera Bookmarks.
    let needle = trimmed.to_lowercase();
    let mut tier2: Vec<(u8, u8, String, OmnibarSuggestion)> = Vec::new();

    for site in saved_sites {
        if let Some(rank) = match_site_rank(site, &needle) {
            let subtitle = site
                .description
                .clone()
                .unwrap_or_else(|| "Pinned Site".to_owned());
            tier2.push((
                rank,
                0,
                site.name.clone(),
                OmnibarSuggestion {
                    tier: OmnibarTier::Site,
                    title: site.name.clone(),
                    subtitle,
                    target: OmnibarTarget::SavedSite {
                        id: site.id.clone(),
                    },
                },
            ));
        }
    }

    for site in starter_sites {
        if let Some(rank) = match_site_rank(site, &needle) {
            let subtitle = site
                .description
                .as_deref()
                .map_or_else(|| "Starter Site".to_owned(), |d| format!("Starter · {d}"));
            tier2.push((
                rank,
                1,
                site.name.clone(),
                OmnibarSuggestion {
                    tier: OmnibarTier::Site,
                    title: site.name.clone(),
                    subtitle,
                    target: OmnibarTarget::StarterSite {
                        id: site.id.clone(),
                    },
                },
            ));
        }
    }

    for bm in bookmarks {
        if let Some(rank) = match_text_rank(&bm.name, &needle) {
            let subtitle = format!(
                "Camera Bookmark · {}",
                format::format_lat_lon(bm.pose.lat_deg, bm.pose.lon_deg)
            );
            tier2.push((
                rank,
                2,
                bm.name.clone(),
                OmnibarSuggestion {
                    tier: OmnibarTier::Bookmark,
                    title: bm.name.clone(),
                    subtitle,
                    target: OmnibarTarget::Bookmark(bm.clone()),
                },
            ));
        }
    }

    tier2.sort_by(|a, b| (a.0, a.1, a.2.as_str()).cmp(&(b.0, b.1, b.2.as_str())));
    for (_, _, _, suggestion) in tier2.into_iter().take(MAX_TIER2_SITES_BOOKMARKS) {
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
        if !e.alt_name.is_empty() && !e.alt_name.eq_ignore_ascii_case(&e.name) {
            sub_parts.push(e.alt_name.clone());
        }
        if let Some(cc) = e.country_code_str() {
            sub_parts.push(cc.to_owned());
        }
        sub_parts.push(e.kind.label().to_owned());
        sub_parts.push(format::format_lat_lon(e.lat_deg, e.lon_deg));
        out.push(OmnibarSuggestion {
            tier: OmnibarTier::OfflineGazetteer,
            title: e.name.clone(),
            subtitle: sub_parts.join(" · "),
            target: OmnibarTarget::Coordinates {
                lat_deg: e.lat_deg,
                lon_deg: e.lon_deg,
                radius_deg: e.radius_deg,
                label: e.name.clone(),
            },
        });
    }

    out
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

fn match_site_rank(site: &SavedSite, needle_lower: &str) -> Option<u8> {
    let mut best = match_text_rank(&site.name, needle_lower);
    if let Some(r) = match_text_rank(&site.id, needle_lower) {
        let adjusted = r.saturating_add(1);
        best = Some(best.map_or(adjusted, |cur| cur.min(adjusted)));
    }
    if let Some(desc) = site.description.as_deref()
        && let Some(r) = match_text_rank(desc, needle_lower)
    {
        let adjusted = r.saturating_add(2);
        best = Some(best.map_or(adjusted, |cur| cur.min(adjusted)));
    }
    best
}

#[cfg(test)]
#[path = "omnibar_tests.rs"]
mod tests;
