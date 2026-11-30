//! Kind-safe style edit dispatch, stream/visibility/CRS mutations, and
//! background band-statistics lifecycle transitions on [`OverlayLayer`].

use std::sync::Arc;

use veldmap_core::geo::Frame;
use veldmap_core::sync::CancelToken;
use veldmap_core::tile::{BandKey, PixelFormat, SourceId, StreamKey, TileStreamSpec};
use veldmap_raster::BandStats;

use crate::clamp_opacity;

use super::super::CrsOverride;
use super::super::asset::RasterAsset;
use super::super::manager::{BandMathEdit, DemMosaicEdit, SingleRasterEdit};
use super::super::mosaic::{CatalogMosaicCompareMode, CatalogMosaicEdit};
use super::super::scene_content::SceneContent;
use super::super::style::{LayerStyle, ScientificStyle};
use super::super::timeline::TimelineCompareMode;
use super::{LayerKind, OverlayLayer};

impl OverlayLayer {
    /// Return the active single-raster [`RasterAsset`] that should receive
    /// background band statistics (`SingleRaster` or active ready `Single`
    /// epoch of a `Timeline`). Multi-scene mosaics (`DynamicSceneMosaic`) are
    /// explicitly excluded so mosaic child scenes never trigger automatic
    /// `BandStats` scans.
    pub(in crate::layers) fn stats_target_asset(&self) -> Option<&RasterAsset> {
        match &self.kind {
            LayerKind::SingleRaster { asset, .. } => Some(asset),
            LayerKind::Timeline(tl) => match tl.active_ready_content() {
                Some(SceneContent::Single(asset)) => Some(asset),
                _ => None,
            },
            LayerKind::BandMath(_) | LayerKind::DynamicMosaic(_) => None,
        }
    }

    pub(in crate::layers) fn has_single_source_rev(
        &self,
        source_id: SourceId,
        decode_rev: u32,
    ) -> bool {
        match &self.kind {
            LayerKind::SingleRaster { asset, .. } => {
                asset.source_id() == source_id && asset.meta().spec.decode_rev == decode_rev
            }
            LayerKind::Timeline(tl) => tl.has_single_source_rev(source_id, decode_rev),
            LayerKind::BandMath(_) | LayerKind::DynamicMosaic(_) => false,
        }
    }

    pub(in crate::layers) fn needs_band_stats(&self) -> Option<BandKey> {
        if !self.is_active() {
            return None;
        }
        let check = |asset: &RasterAsset, style: &LayerStyle| {
            let spec = asset.meta().spec;
            (spec.format == PixelFormat::R32Float
                && !style.is_relief()
                && style.scientific().needs_stats())
            .then_some(spec.band)
        };
        match &self.kind {
            LayerKind::SingleRaster { asset, style, .. } => check(asset, style),
            LayerKind::Timeline(tl) => match (tl.active_ready_content(), tl.single_layer_style()) {
                (Some(SceneContent::Single(asset)), Some(style)) => check(asset, style),
                _ => None,
            },
            // Multi-scene mosaic layers (`DynamicSceneMosaic`) never run
            // automatic `BandStats` scans on child scenes.
            LayerKind::BandMath(_) | LayerKind::DynamicMosaic(_) => None,
        }
    }

    pub(in crate::layers) fn begin_stats_job(&mut self, job_id: u64, cancel: CancelToken) {
        match &mut self.kind {
            LayerKind::SingleRaster { style, .. } => {
                style.scientific_mut().begin_loading(job_id, cancel);
            }
            LayerKind::Timeline(tl) => tl.begin_active_stats_job(job_id, cancel),
            LayerKind::BandMath(_) | LayerKind::DynamicMosaic(_) => {}
        }
    }

    pub(in crate::layers) fn cancel_stats_job(&mut self) {
        match &mut self.kind {
            LayerKind::SingleRaster { style, .. } => {
                style.scientific_mut().cancel_loading();
            }
            LayerKind::Timeline(tl) => tl.cancel_stats_jobs(),
            LayerKind::BandMath(_) | LayerKind::DynamicMosaic(_) => {}
        }
    }

    fn apply_scientific_stats_for_source(
        &mut self,
        source_id: SourceId,
        band: BandKey,
        mut apply: impl FnMut(&mut ScientificStyle) -> bool,
    ) -> bool {
        match &mut self.kind {
            LayerKind::SingleRaster { asset, style, .. } => {
                if asset.source_id() == source_id
                    && asset.meta().spec.band == band
                    && asset.meta().spec.format == PixelFormat::R32Float
                {
                    apply(style.scientific_mut())
                } else {
                    false
                }
            }
            LayerKind::Timeline(tl) => tl.apply_scientific_stats_for_source(source_id, band, apply),
            LayerKind::BandMath(_) | LayerKind::DynamicMosaic(_) => false,
        }
    }

    pub(in crate::layers) fn apply_band_stats_ready(
        &mut self,
        source_id: SourceId,
        band: BandKey,
        stats: Arc<BandStats>,
    ) -> bool {
        self.apply_scientific_stats_for_source(source_id, band, |sci| {
            sci.apply_ready(Arc::clone(&stats));
            true
        })
    }

    pub(in crate::layers) fn apply_band_stats_empty(
        &mut self,
        source_id: SourceId,
        band: BandKey,
        job_id: u64,
    ) -> bool {
        self.apply_scientific_stats_for_source(source_id, band, |sci| sci.apply_empty(job_id))
    }

    pub(in crate::layers) fn apply_band_stats_cancelled(
        &mut self,
        source_id: SourceId,
        band: BandKey,
        job_id: u64,
    ) -> bool {
        self.apply_scientific_stats_for_source(source_id, band, |sci| sci.apply_cancelled(job_id))
    }

    /// Switch a single-raster layer's active stream (`Display` / `Scientific` /
    /// `Relief` / `Categorical` + band index). Returns `true` if the active
    /// stream or track mode changed.
    pub(in crate::layers) fn set_active_stream(
        &mut self,
        spec: TileStreamSpec,
    ) -> Result<bool, String> {
        let LayerKind::SingleRaster { asset, style } = &mut self.kind else {
            return Err(
                "only single-raster layers support switching single-band streams".to_owned(),
            );
        };
        let stream_changed = asset.set_active_stream(spec)?;
        let track_changed = style.on_stream_switched(spec);
        Ok(stream_changed || track_changed)
    }

    pub(in crate::layers) fn set_visible(&mut self, visible: bool) -> bool {
        if self.visible == visible {
            return false;
        }
        self.visible = visible;
        if !visible {
            self.clear_wanted();
        }
        true
    }

    pub(in crate::layers) fn set_opacity(&mut self, opacity: f32) -> bool {
        let clamped = clamp_opacity(opacity);
        if (self.opacity - clamped).abs() <= f32::EPSILON {
            return false;
        }
        self.opacity = clamped;
        true
    }

    /// Apply a `SingleRaster` style edit strictly to `SingleRaster` layers,
    /// rejecting `BandMath` and `Timeline` layers cleanly. Returns `(changed,
    /// superseded_streams)` where `superseded_streams` contains any
    /// `(source_id, old_spec)` whose `decode_rev` changed on a NoData commit.
    pub(in crate::layers) fn apply_single_raster_edit(
        &mut self,
        edit: SingleRasterEdit,
    ) -> (bool, Vec<(SourceId, TileStreamSpec)>) {
        match &mut self.kind {
            LayerKind::SingleRaster { asset, style } => {
                if let SingleRasterEdit::SetNodataOverride(nodata) = edit {
                    let sanitized = nodata.sanitized();
                    let mut superseded = Vec::new();
                    let mut changed = false;
                    match asset.set_nodata_override(sanitized) {
                        Ok(Some(old)) => {
                            superseded.push(old);
                            style.set_nodata_override(sanitized);
                            changed = true;
                        }
                        Ok(None) => {
                            changed = style.set_nodata_override(sanitized);
                        }
                        Err(err) => {
                            tracing::warn!(
                                layer_id = self.id.0,
                                error = %err,
                                "Failed to apply NoData override to raster asset"
                            );
                        }
                    }
                    if changed {
                        style.scientific_mut().reset_stats();
                    }
                    (changed, superseded)
                } else {
                    (style.apply_edit(edit), Vec::new())
                }
            }
            LayerKind::BandMath(_) | LayerKind::Timeline(_) | LayerKind::DynamicMosaic(_) => {
                (false, Vec::new())
            }
        }
    }

    /// Apply a `BandMath` style edit strictly to `BandMath` layers, rejecting
    /// `SingleRaster`, `Timeline`, and `DynamicMosaic` layers cleanly.
    /// Returns `(changed, disabled_scl_streams)`.
    pub(in crate::layers) fn apply_band_math_edit(
        &mut self,
        edit: BandMathEdit,
    ) -> (bool, Vec<StreamKey>) {
        match &mut self.kind {
            LayerKind::BandMath(bm) => {
                if !bm.style.apply_edit(edit) {
                    return (false, Vec::new());
                }
                let mut disabled = Vec::new();
                if matches!(edit, BandMathEdit::SetSclEnabled(false))
                    && let Some(sk) = bm.disable_scl_wanted()
                {
                    disabled.push(sk);
                }
                (true, disabled)
            }
            LayerKind::SingleRaster { .. }
            | LayerKind::Timeline(_)
            | LayerKind::DynamicMosaic(_) => (false, Vec::new()),
        }
    }

    /// Apply a `SingleRaster` style edit strictly to `Timeline` layers.
    pub(in crate::layers) fn apply_timeline_single_raster_edit(
        &mut self,
        edit: SingleRasterEdit,
    ) -> (bool, Vec<(SourceId, TileStreamSpec)>) {
        match &mut self.kind {
            LayerKind::Timeline(tl) => tl.apply_single_raster_edit(edit),
            LayerKind::SingleRaster { .. }
            | LayerKind::BandMath(_)
            | LayerKind::DynamicMosaic(_) => (false, Vec::new()),
        }
    }

    /// Apply a `BandMath` style edit strictly to `Timeline` layers.
    /// Returns `(changed, disabled_scl_streams)`.
    pub(in crate::layers) fn apply_timeline_band_math_edit(
        &mut self,
        edit: BandMathEdit,
    ) -> (bool, Vec<StreamKey>) {
        match &mut self.kind {
            LayerKind::Timeline(tl) => tl.apply_band_math_style_edit(|s| s.apply_edit(edit)),
            LayerKind::SingleRaster { .. }
            | LayerKind::BandMath(_)
            | LayerKind::DynamicMosaic(_) => (false, Vec::new()),
        }
    }

    /// Apply a [`DemMosaicEdit`] strictly to static-grid DEM mosaic layers.
    pub(in crate::layers) fn apply_dem_mosaic_edit(&mut self, edit: DemMosaicEdit) -> bool {
        let LayerKind::DynamicMosaic(mosaic) = &mut self.kind else {
            return false;
        };
        let Some(dm) = mosaic.as_static_grid_mut() else {
            return false;
        };
        match edit {
            DemMosaicEdit::Relief(relief_edit) => dm.apply_relief_edit(relief_edit),
            DemMosaicEdit::RetryFailed => dm.retry_failed(),
        }
    }

    /// Apply a [`CatalogMosaicEdit`] strictly to catalog-backed temporal mosaic
    /// layers.
    pub(in crate::layers) fn apply_catalog_mosaic_edit(
        &mut self,
        edit: CatalogMosaicEdit,
    ) -> (bool, Vec<StreamKey>) {
        let LayerKind::DynamicMosaic(mosaic) = &mut self.kind else {
            return (false, Vec::new());
        };
        let Some(cm) = mosaic.as_catalog_mut() else {
            return (false, Vec::new());
        };
        cm.apply_edit(edit)
    }

    /// Reset intra-layer epoch swipe back to `Single` only if this layer is
    /// currently in `EpochSwipe` mode, leaving `ScalarDiff` and `CrossFade`
    /// untouched.
    pub(in crate::layers) fn exit_epoch_swipe_if_active(&mut self) -> bool {
        match &mut self.kind {
            LayerKind::Timeline(tl) => {
                matches!(tl.compare(), TimelineCompareMode::EpochSwipe { .. })
                    && tl.set_compare_mode(TimelineCompareMode::Single)
            }
            LayerKind::DynamicMosaic(mosaic) => mosaic.as_catalog_mut().is_some_and(|cm| {
                matches!(cm.compare(), CatalogMosaicCompareMode::EpochSwipe)
                    && cm
                        .apply_edit(CatalogMosaicEdit::SetCompareMode(
                            CatalogMosaicCompareMode::Single,
                        ))
                        .0
            }),
            LayerKind::SingleRaster { .. } | LayerKind::BandMath(_) => false,
        }
    }

    pub(in crate::layers) fn apply_rebound_frame(
        &mut self,
        frame: Frame,
        crs_override: Option<CrsOverride>,
        relaid: u64,
    ) {
        if let LayerKind::SingleRaster { asset, .. } = &mut self.kind {
            asset.apply_rebound_frame(frame, crs_override, relaid);
            self.last_error = None;
        }
    }
}
