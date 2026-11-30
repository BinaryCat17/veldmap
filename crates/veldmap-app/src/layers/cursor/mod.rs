//! Non-blocking zoom-invariant CPU cursor pixel readout (`CursorProber`)
//! supporting Display RGBA8, Scientific raw+physical `f64` values with units,
//! Categorical discrete class IDs (with ESA Sentinel-2 `SCL` class names),
//! analytical DEM/DSM terrain relief (`Elevation`, `Slope (°)`, `Aspect`),
//! multi-asset `BandMath` readouts, and dual-epoch `Timeline` scalar diff
//! (`Δ = B - A`) readouts.

mod inspect;
mod resolve;
mod sample;

use std::sync::{Arc, Mutex};

use veldmap_core::sync::{CancelToken, Wakeup, lock_unpoisoned};
use veldmap_core::tile::{BandKey, PixelFormat, SourceId};

use super::LayerId;
use super::band_math::BandMathReadout;
use super::mosaic::SceneProvenance;
use super::runtime::OverlayRuntime;
use super::stack::LayerStack;

pub(crate) use inspect::ClickInspectLayerEntry;
pub(super) use inspect::ClickInspector;
use resolve::{ResolvedProbe, resolve_topmost_probe};
use sample::build_probe_job;

/// Which epoch side of an intra-layer `Epoch A <-> B` swipe is visible under
/// the cursor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CursorEpochSide {
    EpochA,
    EpochB,
}

/// Cursor and Click-to-Inspect swipe filter matching the visible side of
/// between-layer and intra-layer `Epoch A <-> B` swipe curtains.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CursorSwipeFilter {
    /// Between-layers swipe: skip the layer clipped away on this half-plane.
    ExcludeLayer(LayerId),
    /// Intra-layer `Epoch A <-> B` swipe: probe strictly `side` on `layer_id`.
    IntraLayerEpoch {
        layer_id: LayerId,
        side: CursorEpochSide,
    },
}

/// Per-epoch scalar sample state inside [`TemporalDiffReadout`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum DiffEpochSample {
    Value(f64),
    Masked,
    Nodata,
    Unavailable,
}

/// Zoom-invariant dual-epoch scalar difference readout (`Δ = B - A`) for a
/// `Timeline` layer in `ScalarDiff` comparison mode.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TemporalDiffReadout {
    pub(crate) formula_label: String,
    pub(crate) label_a: String,
    pub(crate) label_b: String,
    pub(crate) sample_a: DiffEpochSample,
    pub(crate) sample_b: DiffEpochSample,
    pub(crate) delta: Option<f64>,
    pub(crate) has_unavailable: bool,
}

/// Classified value returned by a zoom-invariant CPU cursor probe.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum CursorReadoutValue {
    Rgba([u8; 4]),
    Scalar {
        raw: f64,
        physical: f64,
    },
    Categorical {
        class_id: u16,
        class_name: Option<&'static str>,
    },
    BandMath(BandMathReadout),
    TemporalDiff(TemporalDiffReadout),
    Terrain {
        elevation: f64,
        slope_deg: Option<f64>,
        aspect_deg: Option<f64>,
        vertical_label: Option<String>,
        has_unavailable: bool,
    },
    Nodata,
    Pending,
    Unavailable,
}

/// Zoom-invariant CPU cursor readout for the topmost visible overlay covering
/// the cursor position.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CursorReadout {
    pub(crate) layer_name: String,
    pub(crate) is_remote: bool,
    /// Base-image pixel coordinates when known (`None` while an unopened
    /// `DemMosaic` geocell is still opening or returned `404` ocean).
    pub(crate) pixel: Option<(u32, u32)>,
    pub(crate) source_pixel_size_m: Option<(f64, f64)>,
    pub(crate) units: Option<String>,
    pub(crate) has_affine_scaling: bool,
    pub(crate) log10_db: bool,
    /// Exact winning scene provenance (`scene_id`, UTC acquisition timestamp,
    /// MGRS tile, cloud cover) for catalog mosaics and dated epochs.
    pub(crate) provenance: Option<SceneProvenance>,
    pub(crate) value: CursorReadoutValue,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct CatalogSceneProbeKey {
    pub(super) sources: [Option<SourceId>; 5],
    pub(super) pixels: [Option<(u32, u32)>; 5],
}

impl CatalogSceneProbeKey {
    fn involves_source(self, source_id: SourceId) -> bool {
        self.sources.contains(&Some(source_id))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ProbeKey {
    Single {
        source: SourceId,
        relaid: u64,
        band: BandKey,
        format: PixelFormat,
        decode_rev: u32,
        is_scl_palette: bool,
        is_relief: bool,
        x: u32,
        y: u32,
    },
    BandMath {
        layer_id: LayerId,
        style_rev: u64,
        sources: [Option<SourceId>; 5],
        pixels: [Option<(u32, u32)>; 5],
    },
    TemporalDiff {
        layer_id: LayerId,
        style_rev: u64,
        sources_a: [Option<SourceId>; 4],
        sources_b: [Option<SourceId>; 4],
        pixels_a: [Option<(u32, u32)>; 4],
        pixels_b: [Option<(u32, u32)>; 4],
    },
    CatalogMosaic {
        layer_id: LayerId,
        style_rev: u64,
        is_scalar_diff: bool,
        scenes_b: Vec<CatalogSceneProbeKey>,
        scenes_a: Vec<CatalogSceneProbeKey>,
    },
}

impl ProbeKey {
    fn involves_source(&self, source_id: SourceId) -> bool {
        match self {
            Self::Single { source, .. } => *source == source_id,
            Self::BandMath { sources, .. } => sources.contains(&Some(source_id)),
            Self::TemporalDiff {
                sources_a,
                sources_b,
                ..
            } => sources_a.contains(&Some(source_id)) || sources_b.contains(&Some(source_id)),
            Self::CatalogMosaic {
                scenes_b, scenes_a, ..
            } => {
                scenes_b.iter().any(|s| s.involves_source(source_id))
                    || scenes_a.iter().any(|s| s.involves_source(source_id))
            }
        }
    }
}

/// RAII guard ensuring an evicted, cancelled, or panicked cursor readout job
/// never leaves `CursorProbeCache` permanently stuck in `pending`.
pub(super) struct CursorProbeGuard {
    cache: Arc<Mutex<CursorProbeCache>>,
    probe_key: ProbeKey,
    wakeup: Wakeup,
    settled: bool,
}

impl CursorProbeGuard {
    fn new(cache: Arc<Mutex<CursorProbeCache>>, probe_key: ProbeKey, wakeup: Wakeup) -> Self {
        Self {
            cache,
            probe_key,
            wakeup,
            settled: false,
        }
    }

    pub(super) fn resolve(
        mut self,
        value: CursorReadoutValue,
        provenance: Option<SceneProvenance>,
        pixel: Option<(u32, u32)>,
    ) {
        self.settled = true;
        let should_wake = {
            let mut guard = lock_unpoisoned(&self.cache);
            if guard.active_key.as_ref() == Some(&self.probe_key) {
                guard.resolved_key = Some(self.probe_key.clone());
                guard.resolved_value = value;
                guard.resolved_provenance = provenance;
                guard.resolved_pixel = pixel;
                guard.active_key = None;
                guard.active_cancel = None;
                true
            } else {
                false
            }
        };
        if should_wake {
            (self.wakeup)();
        }
    }

    pub(super) fn clear_transient(mut self) {
        self.settled = true;
        self.cleanup_if_active();
    }

    fn cleanup_if_active(&self) {
        let should_wake = {
            let mut guard = lock_unpoisoned(&self.cache);
            if guard.active_key.as_ref() == Some(&self.probe_key) {
                guard.active_key = None;
                guard.active_cancel = None;
                true
            } else {
                false
            }
        };
        if should_wake {
            (self.wakeup)();
        }
    }
}

impl Drop for CursorProbeGuard {
    fn drop(&mut self) {
        if !self.settled {
            self.cleanup_if_active();
        }
    }
}

struct CursorProbeCache {
    active_key: Option<ProbeKey>,
    active_cancel: Option<CancelToken>,
    resolved_key: Option<ProbeKey>,
    resolved_value: CursorReadoutValue,
    resolved_provenance: Option<SceneProvenance>,
    resolved_pixel: Option<(u32, u32)>,
}

impl Default for CursorProbeCache {
    fn default() -> Self {
        Self {
            active_key: None,
            active_cancel: None,
            resolved_key: None,
            resolved_value: CursorReadoutValue::Unavailable,
            resolved_provenance: None,
            resolved_pixel: None,
        }
    }
}

/// Manages single-flight cancelled-on-move base-resolution CPU pixel probes on
/// `fast_pool` (local rasters) or `remote_pool` (cache-only remote COGs) without
/// ever blocking the UI thread or spinning on queue saturation.
pub(super) struct CursorProber {
    cache: Arc<Mutex<CursorProbeCache>>,
}

impl CursorProber {
    pub(super) fn new() -> Self {
        Self {
            cache: Arc::new(Mutex::new(CursorProbeCache::default())),
        }
    }

    pub(super) fn cancel(&self) {
        let prev_cancel = {
            let mut state = lock_unpoisoned(&self.cache);
            state.active_key = None;
            state.active_cancel.take()
        };
        if let Some(cancel) = prev_cancel {
            cancel.cancel();
        }
    }

    pub(super) fn invalidate_source(&self, source_id: SourceId) {
        let prev_cancel = {
            let mut state = lock_unpoisoned(&self.cache);
            let matches = state
                .active_key
                .as_ref()
                .is_some_and(|k| k.involves_source(source_id))
                || state
                    .resolved_key
                    .as_ref()
                    .is_some_and(|k| k.involves_source(source_id));
            if matches {
                let tok = state.active_cancel.take();
                *state = CursorProbeCache::default();
                tok
            } else {
                None
            }
        };
        if let Some(tok) = prev_cancel {
            tok.cancel();
        }
    }

    /// Clear a cached `Unavailable` or partial `BandMath` / `TemporalDiff` probe
    /// for `source_id` so newly uploaded remote COG chunks are picked up on the
    /// next hover frame without discarding complete resolved readouts or
    /// cancelling in-flight probes.
    pub(super) fn invalidate_unavailable_for_source(&self, source_id: SourceId) {
        let mut state = lock_unpoisoned(&self.cache);
        let should_clear = state
            .resolved_key
            .as_ref()
            .is_some_and(|k| k.involves_source(source_id))
            && match &state.resolved_value {
                CursorReadoutValue::Unavailable => true,
                CursorReadoutValue::BandMath(bm) => bm.has_unavailable,
                CursorReadoutValue::TemporalDiff(td) => td.has_unavailable,
                CursorReadoutValue::Terrain {
                    has_unavailable, ..
                } => *has_unavailable,
                _ => false,
            };
        if should_clear {
            state.resolved_key = None;
        }
    }

    fn submit_probe(
        &self,
        resolved: &ResolvedProbe<'_>,
        probe_key: ProbeKey,
        cancel: CancelToken,
        runtime: &Arc<OverlayRuntime>,
    ) -> bool {
        let rt = Arc::clone(runtime);
        let probe_guard = CursorProbeGuard::new(
            Arc::clone(&self.cache),
            probe_key.clone(),
            Arc::clone(&runtime.wakeup),
        );
        let Some((job, is_remote)) = build_probe_job(resolved, cancel, rt, probe_guard) else {
            return false;
        };
        let pool = runtime.pool_for_source(is_remote);
        runtime.try_submit_guarded(pool, job, false, move || {
            let mut state = lock_unpoisoned(&self.cache);
            if state.active_key.as_ref() == Some(&probe_key) {
                state.active_key = None;
                state.active_cancel = None;
            }
        })
    }

    pub(super) fn query(
        &self,
        stack: &LayerStack,
        runtime: &Arc<OverlayRuntime>,
        lat_deg: f64,
        lon_deg: f64,
        swipe_filter: Option<CursorSwipeFilter>,
    ) -> Option<CursorReadout> {
        let Some(resolved) = resolve_topmost_probe(stack, lat_deg, lon_deg, swipe_filter) else {
            self.cancel();
            return None;
        };

        let Some(probe_key) = resolved.probe_key() else {
            self.cancel();
            return None;
        };
        let (submit_cancel, prev_cancel) = {
            let mut state = lock_unpoisoned(&self.cache);
            if state.resolved_key.as_ref() == Some(&probe_key) {
                let mut readout = resolved.build_readout(state.resolved_value.clone());
                if let Some(prov) = &state.resolved_provenance {
                    readout.provenance = Some(prov.clone());
                }
                if let Some(px) = state.resolved_pixel {
                    readout.pixel = Some(px);
                }
                return Some(readout);
            }
            if state.active_key.as_ref() != Some(&probe_key) {
                let prev = state.active_cancel.take();
                let cancel = runtime.shutdown.child_token();
                state.active_key = Some(probe_key.clone());
                state.active_cancel = Some(cancel.clone());
                (Some(cancel), prev)
            } else {
                (None, None)
            }
        };
        if let Some(prev) = prev_cancel {
            prev.cancel();
        }

        if let Some(cancel) = submit_cancel
            && !self.submit_probe(&resolved, probe_key, cancel, runtime)
        {
            return Some(resolved.build_readout(CursorReadoutValue::Unavailable));
        }

        Some(resolved.build_readout(CursorReadoutValue::Pending))
    }
}
