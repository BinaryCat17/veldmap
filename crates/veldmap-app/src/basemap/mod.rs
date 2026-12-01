//! Live + offline planetary tile-stream orchestration ([`TileStreamManager`])
//! and UI-facing status DTOs for 1 Pass-1 opaque basemap plus multiple stacked
//! Pass-2 transparent `WebMercator` XYZ tile overlays.
//!
//! Coordinates the lazy bundled offline NASA Blue Marble provider
//! ([`bundled::BundledBasemapProvider`]) and the multi-source async HTTP
//! streaming pipeline (`LiveTilePipeline`) over an injected fast-lane
//! `DecodePoolHandle`, enforcing:
//! - `0` live HTTP requests for `PolarCap` keys (always routed to bundled
//!   `SourceId::BUNDLED_BASEMAP` offline polar caps)
//! - `0` live HTTP requests above per-source `max_level`
//! - Independent `WebMercator` traversal (`traverse_non_polar`), premultiplied-
//!   alpha VRAM partitioning (`PASS2_XYZ_DECODE_REV`), and `pin_root = false`
//!   for Pass-2 transparent XYZ overlays (even when Pass-1 is `EllipsoidOnly`)
//! - Per-source isolated streaming status counters so one failing overlay never
//!   marks the Pass-1 basemap offline
//! - Shared `< 50%` VRAM appetite capping across bundled + Pass-1 + Pass-2 tiles

mod adapters;
mod bundled;
mod manager;
mod polar_rim;
#[cfg(not(any(test, feature = "test-support")))]
mod policy;
#[cfg(any(test, feature = "test-support"))]
pub mod policy;
mod scheduler;
mod xyz_overlays;

use veldmap_core::tile::SourceId;
use veldmap_net::NetworkStatus;

#[cfg(any(test, feature = "test-support"))]
pub use bundled::{BUNDLED_BASEMAP_CONFIG, BUNDLED_BASEMAP_JPEG, BUNDLED_MAX_LEVEL};
pub(crate) use manager::{TileStreamManager, TileStreamManagerDeps};
pub(crate) use policy::PASS2_XYZ_DECODE_REV;
pub(crate) use xyz_overlays::XyzOverlayOpenSpec;

/// Monotonic session-local identifier for an active Pass-2 transparent XYZ
/// overlay layer managed by [`TileStreamManager`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct XyzOverlayId(pub(crate) u64);

/// Infallible UI edit operations applied to a Pass-2 transparent XYZ overlay.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum XyzOverlayEdit {
    SetVisible(bool),
    SetOpacity(f32),
    MoveUp,
    MoveDown,
    Remove,
    Retry,
}

/// App-owned view of live HTTP streaming status so `ui/` never depends on
/// `veldmap-net` types directly.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct LiveStreamStatus {
    pub(crate) in_flight: usize,
    pub(crate) queued: usize,
    pub(crate) failed_count: u64,
    pub(crate) offline: bool,
    pub(crate) last_error: Option<String>,
}

impl From<NetworkStatus> for LiveStreamStatus {
    fn from(status: NetworkStatus) -> Self {
        Self {
            in_flight: status.in_flight,
            queued: status.queued,
            failed_count: status.failed_count,
            offline: status.offline,
            last_error: status.last_error,
        }
    }
}

/// Plain read-only basemap status view model passed to UI toolbar controls so
/// `ui::basemap` never depends directly on [`TileStreamManager`] or `veldmap-net`.
#[derive(Clone, Debug, Default)]
pub(crate) struct BasemapStatusSnapshot {
    pub(crate) stream: LiveStreamStatus,
    pub(crate) live_pipeline_error: Option<String>,
    pub(crate) config_error: Option<String>,
    pub(crate) offline_mode: bool,
    pub(crate) streaming_paused: bool,
}

/// Plain read-only Pass-2 transparent XYZ overlay summary passed to `ui::layers`
/// so UI cards stay strictly presentation-only.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct XyzOverlaySummary {
    pub(crate) id: XyzOverlayId,
    pub(crate) profile_name: Option<String>,
    pub(crate) name: String,
    pub(crate) attribution: String,
    pub(crate) max_level: u8,
    pub(crate) visible: bool,
    pub(crate) opacity: f32,
    pub(crate) status: LiveStreamStatus,
    pub(crate) config_error: Option<String>,
    pub(crate) offline_mode: bool,
    pub(crate) streaming_paused: bool,
}

/// Explicit outcome returned by [`TileStreamManager::sync_settings`] so the
/// caller (`SceneState`) owns GPU cache and upload queue mutations directly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BasemapSyncOutcome {
    pub(crate) changed: bool,
    /// Superseded Pass-1 `decode_rev == 0` live source to evict from GPU/upload
    /// caches (never evicts `decode_rev == PASS2_XYZ_DECODE_REV` Pass-2 tiles).
    pub(crate) evict_source: Option<SourceId>,
    /// Superseded Pass-2 `decode_rev == PASS2_XYZ_DECODE_REV` sources to evict
    /// from GPU/upload caches.
    pub(crate) evict_pass2_sources: Vec<SourceId>,
    pub(crate) evict_polar_revs: bool,
}

/// Explicit outcome returned by [`TileStreamManager::edit_xyz_overlay`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct XyzOverlayMutation {
    pub(crate) changed: bool,
    pub(crate) evict_pass2_source: Option<SourceId>,
}
