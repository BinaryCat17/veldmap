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
use super::super::local_lens::{LocalLensSpec, LocalLensState};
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
            LayerKind::SingleRaster {
                asset,
                style,
                local_lens,
                ..
            } => {
                if local_lens.is_some() {
                    None
                } else {
                    check(asset, style)
                }
            }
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
    /// `Relief` / `Categorical` + band index), automatically reverting any
    /// active [`LocalLensState`] back to the single-band view. Returns
    /// `(changed, deactivated_lens_streams)`.
    pub(in crate::layers) fn set_active_stream(
        &mut self,
        spec: TileStreamSpec,
    ) -> Result<(bool, Vec<StreamKey>), String> {
        let LayerKind::SingleRaster {
            asset,
            style,
            local_lens,
            ..
        } = &mut self.kind
        else {
            return Err(
                "only single-raster layers support switching single-band streams".to_owned(),
            );
        };
        let stream_changed = asset.set_active_stream(spec)?;
        let mut deactivated = Vec::new();
        let lens_cleared = if let Some(mut lens) = local_lens.take() {
            lens.clear_wanted();
            for b in lens.band_assets() {
                let k = b.meta().stream_key();
                if !deactivated.contains(&k) {
                    deactivated.push(k);
                }
            }
            true
        } else {
            false
        };
        let track_changed = style.on_stream_switched(spec);
        Ok((lens_cleared || stream_changed || track_changed, deactivated))
    }

    /// Activate, switch, or revert (`None`) a reversible multispectral
    /// [`LocalLensState`] inside `LayerKind::SingleRaster` while sharing the
    /// single warm `Arc<dyn RasterSource>` / `SourceId` / `CRS Override` /
    /// `NodataOverride`. Returns `(changed, deactivated_streams)`.
    pub(in crate::layers) fn set_local_lens(
        &mut self,
        spec: Option<LocalLensSpec>,
    ) -> Result<(bool, Vec<StreamKey>), String> {
        let LayerKind::SingleRaster {
            asset,
            local_lens,
            role_overrides,
            ..
        } = &mut self.kind
        else {
            return Err("local multispectral lenses apply only to single-raster layers".to_owned());
        };
        let mut deactivated = Vec::new();
        match spec {
            None => {
                let Some(mut prev) = local_lens.take() else {
                    return Ok((false, Vec::new()));
                };
                prev.clear_wanted();
                for b in prev.band_assets() {
                    let k = b.meta().stream_key();
                    if !deactivated.contains(&k) {
                        deactivated.push(k);
                    }
                }
                Ok((true, deactivated))
            }
            Some(lens_spec) => {
                let next = LocalLensState::from_asset(asset, lens_spec)?;
                *role_overrides = next.role_overrides().to_vec();
                if let Some(mut prev) = local_lens.replace(Box::new(next)) {
                    prev.clear_wanted();
                    for b in prev.band_assets() {
                        let k = b.meta().stream_key();
                        if !deactivated.contains(&k) {
                            deactivated.push(k);
                        }
                    }
                } else {
                    asset.clear_wanted();
                    deactivated.push(asset.meta().stream_key());
                }
                if let Some(active) = local_lens.as_deref() {
                    let active_keys: Vec<StreamKey> = active
                        .band_assets()
                        .iter()
                        .map(|b| b.meta().stream_key())
                        .collect();
                    deactivated.retain(|k| !active_keys.contains(k));
                }
                Ok((true, deactivated))
            }
        }
    }

    /// Assign or update a single semantic band-role override (`▸ Raw Bands`)
    /// on a `SingleRaster` layer without forcing a Lens to activate while raw
    /// bands are displayed. When a [`LocalLensState`] is already active,
    /// rebuilds its band bindings cleanly in place while preserving its style.
    pub(in crate::layers) fn set_local_band_role_override(
        &mut self,
        override_entry: super::super::local_lens::LocalBandRoleOverride,
    ) -> Result<(bool, Vec<StreamKey>), String> {
        let LayerKind::SingleRaster {
            asset,
            local_lens,
            role_overrides,
            ..
        } = &mut self.kind
        else {
            return Err(
                "local multispectral band roles apply only to single-raster layers".to_owned(),
            );
        };
        let desc = asset.source().description();
        let mut candidate = role_overrides.clone();
        candidate.push(override_entry);
        let sanitized = super::super::local_lens::sanitize_role_overrides(desc, &candidate);
        if sanitized == *role_overrides {
            return Ok((false, Vec::new()));
        }
        let mut deactivated = Vec::new();
        if let Some(active) = local_lens.as_deref() {
            let next = LocalLensState::from_asset(
                asset,
                LocalLensSpec {
                    recipe_id: active.recipe_id().to_owned(),
                    role_overrides: sanitized.clone(),
                    style: Some(active.style().to_spec()),
                },
            )?;
            *role_overrides = next.role_overrides().to_vec();
            if let Some(mut prev) = local_lens.replace(Box::new(next)) {
                prev.clear_wanted();
                for b in prev.band_assets() {
                    let k = b.meta().stream_key();
                    if !deactivated.contains(&k) {
                        deactivated.push(k);
                    }
                }
            }
            if let Some(cur) = local_lens.as_deref() {
                let active_keys: Vec<StreamKey> = cur
                    .band_assets()
                    .iter()
                    .map(|b| b.meta().stream_key())
                    .collect();
                deactivated.retain(|k| !active_keys.contains(k));
            }
        } else {
            *role_overrides = sanitized;
        }
        Ok((true, deactivated))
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
            LayerKind::SingleRaster {
                asset,
                style,
                local_lens,
                ..
            } => {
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
                    if let Some(lens) = local_lens.as_deref_mut() {
                        match lens.set_nodata_override(sanitized) {
                            Ok(lens_superseded) => {
                                if !lens_superseded.is_empty() {
                                    changed = true;
                                    superseded.extend(lens_superseded);
                                }
                            }
                            Err(err) => {
                                tracing::warn!(
                                    layer_id = self.id.0,
                                    error = %err,
                                    "Failed to apply NoData override to local lens bands"
                                );
                            }
                        }
                    }
                    if changed {
                        style.scientific_mut().reset_stats();
                    }
                    (changed, superseded)
                } else if let SingleRasterEdit::LocalLensStyle(bm_edit) = edit {
                    let changed = local_lens
                        .as_deref_mut()
                        .is_some_and(|lens| lens.apply_band_math_edit(bm_edit));
                    (changed, Vec::new())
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
    /// Returns `(changed, disabled_qa_streams)`.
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
                if matches!(edit, BandMathEdit::SetQaMaskEnabled(false))
                    && let Some(sk) = bm.disable_qa_wanted()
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
    /// Returns `(changed, disabled_qa_streams)`.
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
        if let LayerKind::SingleRaster {
            asset, local_lens, ..
        } = &mut self.kind
        {
            let frame_arc = Arc::new(frame);
            asset.apply_rebound_frame_arc(Arc::clone(&frame_arc), crs_override.clone(), relaid);
            if let Some(lens) = local_lens.as_deref_mut() {
                lens.apply_rebound_frame(&frame_arc, relaid, crs_override);
            }
            self.last_error = None;
        }
    }
}
