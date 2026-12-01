//! Presentation-only DTOs for the 5-Tier Local-First Omnibar.
//!
//! Strictly free of `veldmap-net`, `veldmap-storage`, `SceneState`, and OS I/O
//! references so `ui/` can render suggestions and emit typed selection actions
//! without violating presentation-only isolation.

use veldmap_core::geo::{FootprintBounds, ParsedLocation};

use crate::storage::session::CameraBookmark;
use crate::vectors::FeatureRef;

/// Source tier of an [`OmnibarSuggestion`], ordered from fastest/highest-priority
/// local matches (Tiers 1–4, `< 1 ms`, `0` HTTP) down to explicit Enter-only
/// online geocoder matches (Tier 5).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum OmnibarTier {
    /// Tier 1: Decimal degrees, DMS, or MGRS (`parse_location`).
    Coordinates,
    /// Tier 2a: Curated starter Site or user-pinned Saved Site.
    Site,
    /// Tier 2b: Saved camera bookmark.
    Bookmark,
    /// Tier 3: Loaded vector parcel / field feature (`FeatureTable`).
    VectorFeature,
    /// Tier 4: Offline `.bin.zst` gazetteer place (`veldmap-storage`).
    OfflineGazetteer,
    /// Tier 5: Strictly opt-in, Enter-only Nominatim `jsonv2` online match.
    OnlineGeocode,
}

impl OmnibarTier {
    /// Compact badge label displayed on each dropdown suggestion row.
    pub(crate) const fn badge_label(self) -> &'static str {
        match self {
            Self::Coordinates => "Coords",
            Self::Site => "Site",
            Self::Bookmark => "Bookmark",
            Self::VectorFeature => "Parcel",
            Self::OfflineGazetteer => "Place (offline)",
            Self::OnlineGeocode => "Online",
        }
    }
}

/// Destination executed when the user selects an [`OmnibarSuggestion`].
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum OmnibarTarget {
    /// Fly camera to a parsed DD/DMS/MGRS coordinate.
    Location(ParsedLocation),
    /// Activate a curated built-in starter Site preset by stable ID.
    StarterSite { id: String },
    /// Activate a user-pinned Saved Site by stable ID.
    SavedSite { id: String },
    /// Fly camera to a saved camera bookmark pose.
    Bookmark(CameraBookmark),
    /// Focus and highlight a feature inside a loaded vector layer.
    VectorFeature {
        feature_ref: FeatureRef,
        bounds: Option<FootprintBounds>,
    },
    /// Fly camera to an offline gazetteer place or online geocode match.
    Coordinates {
        lat_deg: f64,
        lon_deg: f64,
        radius_deg: f64,
        label: String,
    },
}

/// Single ranked Omnibar suggestion row rendered by presentation-only `ui/`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct OmnibarSuggestion {
    pub(crate) tier: OmnibarTier,
    pub(crate) title: String,
    pub(crate) subtitle: String,
    pub(crate) target: OmnibarTarget,
}

/// Observable status of the strictly opt-in, Enter-only online geocoder.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum OnlineGeocodeStatus {
    #[default]
    Idle,
    Searching {
        query: String,
    },
    NoResults {
        query: String,
    },
    Error(String),
}
