//! Persisted multi-temporal `Timeline` entries (`SavedTimelineEpochSource`,
//! `SavedTimelineEpoch`, `SavedTimelineEntry`).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use veldmap_core::domain::find_product_recipe;

use crate::colormap::ColormapId;
use crate::layers::{
    BandMathStyleSpec, CrsOverride, LayerStyleSpec, StacCogAuthMode, TimelineCompareMode,
    TimelineEpochPersistSource, TimelinePersistEntry,
};
use crate::{clamp_opacity, clamp_unit_ratio};

use super::super::wire::{
    SavedBandMathStyle, SavedCrsOverride, SavedLayerStyle, deserialize_lossy_opt,
    deserialize_lossy_tagged_default,
};
use super::band_math::SavedBandAssetSource;
use super::remote::SavedRemoteAssetRef;
use super::{
    default_diff_max, default_diff_min, default_one_f32, default_true, sanitize_diff_stretch,
};

/// Saved epoch source inside [`SavedTimelineEpoch`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub(crate) enum SavedTimelineEpochSource {
    LocalSingle {
        path: PathBuf,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_lossy_opt"
        )]
        crs_override: Option<SavedCrsOverride>,
    },
    RemoteSingle {
        #[serde(flatten)]
        remote: SavedRemoteAssetRef,
        #[serde(default)]
        is_scl: bool,
    },
    BandMath {
        bands: Vec<SavedBandAssetSource>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        qa: Option<SavedBandAssetSource>,
    },
}

impl SavedTimelineEpochSource {
    pub(super) fn from_persist(src: &TimelineEpochPersistSource) -> Self {
        match src {
            TimelineEpochPersistSource::LocalSingle { path, crs_override } => Self::LocalSingle {
                path: path.clone(),
                crs_override: crs_override.as_ref().map(SavedCrsOverride::from),
            },
            TimelineEpochPersistSource::RemoteSingle { remote, is_scl } => Self::RemoteSingle {
                remote: SavedRemoteAssetRef::from_persist(remote),
                is_scl: *is_scl,
            },
            TimelineEpochPersistSource::BandMath { bands, qa } => Self::BandMath {
                bands: bands
                    .iter()
                    .map(SavedBandAssetSource::from_persist)
                    .collect(),
                qa: qa.as_ref().map(SavedBandAssetSource::from_persist),
            },
        }
    }

    pub(crate) fn local_crs_override(&self) -> Option<CrsOverride> {
        match self {
            Self::LocalSingle { crs_override, .. } => crs_override.as_ref().map(CrsOverride::from),
            _ => None,
        }
    }

    pub(super) fn for_each_band_asset_mut(&mut self, mut f: impl FnMut(&mut SavedBandAssetSource)) {
        if let Self::BandMath { bands, qa } = self {
            for src in bands.iter_mut().chain(qa.iter_mut()) {
                f(src);
            }
        }
    }

    fn sanitize(&mut self) -> bool {
        match self {
            Self::LocalSingle { path, .. } => !path.as_os_str().is_empty(),
            Self::RemoteSingle { remote, .. } => remote.sanitize(),
            Self::BandMath { bands, qa } => {
                if bands.is_empty() || !bands.iter_mut().all(SavedBandAssetSource::sanitize) {
                    return false;
                }
                if let Some(q) = qa
                    && !q.sanitize()
                {
                    *qa = None;
                }
                true
            }
        }
    }
}

/// Saved chronological epoch inside [`SavedTimelineEntry`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct SavedTimelineEpoch {
    pub(crate) label: String,
    pub(crate) date_label: String,
    #[serde(default)]
    pub(crate) sort_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cloud_cover: Option<f32>,
    pub(crate) source: SavedTimelineEpochSource,
}

/// Saved multi-temporal `Timeline` layer entry.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct SavedTimelineEntry {
    pub(crate) title: String,
    #[serde(default = "default_true")]
    pub(crate) visible: bool,
    #[serde(default = "default_one_f32")]
    pub(crate) opacity: f32,
    pub(crate) epochs: Vec<SavedTimelineEpoch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) recipe_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(in crate::storage) band_math_style: Option<SavedBandMathStyle>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(in crate::storage) single_style: Option<SavedLayerStyle>,
    #[serde(default)]
    pub(crate) active_idx: usize,
    #[serde(default, deserialize_with = "deserialize_lossy_tagged_default")]
    pub(crate) compare: TimelineCompareMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) max_cloud_cover: Option<f32>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    pub(in crate::storage) diff_colormap: Option<ColormapId>,
    #[serde(default)]
    pub(crate) diff_invert_colormap: bool,
    #[serde(default = "default_diff_min")]
    pub(crate) diff_stretch_min: f64,
    #[serde(default = "default_diff_max")]
    pub(crate) diff_stretch_max: f64,
}

impl Default for SavedTimelineEntry {
    fn default() -> Self {
        Self {
            title: String::new(),
            visible: true,
            opacity: 1.0,
            epochs: Vec::new(),
            recipe_id: None,
            band_math_style: None,
            single_style: None,
            active_idx: 0,
            compare: TimelineCompareMode::Single,
            max_cloud_cover: None,
            diff_colormap: Some(ColormapId::RdBu),
            diff_invert_colormap: false,
            diff_stretch_min: -0.5,
            diff_stretch_max: 0.5,
        }
    }
}

impl SavedTimelineEntry {
    pub(super) fn from_persist(entry: TimelinePersistEntry) -> Self {
        Self {
            title: entry.title,
            visible: entry.visible,
            opacity: entry.opacity,
            epochs: entry
                .epochs
                .into_iter()
                .map(|e| SavedTimelineEpoch {
                    label: e.label,
                    date_label: e.date_label,
                    sort_key: e.sort_key,
                    cloud_cover: e.cloud_cover,
                    source: SavedTimelineEpochSource::from_persist(&e.source),
                })
                .collect(),
            recipe_id: entry.recipe_id,
            band_math_style: entry.band_math_style.as_ref().map(SavedBandMathStyle::from),
            single_style: entry.single_style.as_ref().map(SavedLayerStyle::from),
            active_idx: entry.active_idx,
            compare: entry.compare,
            max_cloud_cover: entry.max_cloud_cover,
            diff_colormap: Some(entry.diff_colormap),
            diff_invert_colormap: entry.diff_invert_colormap,
            diff_stretch_min: entry.diff_stretch_min,
            diff_stretch_max: entry.diff_stretch_max,
        }
    }

    pub(super) fn visit_local_paths_mut(&mut self, mut f: impl FnMut(&mut PathBuf)) {
        for epoch in &mut self.epochs {
            match &mut epoch.source {
                SavedTimelineEpochSource::LocalSingle { path, .. } => f(path),
                SavedTimelineEpochSource::RemoteSingle { .. } => {}
                src @ SavedTimelineEpochSource::BandMath { .. } => {
                    src.for_each_band_asset_mut(|asset| asset.visit_local_path_mut(&mut f));
                }
            }
        }
    }

    pub(super) fn map_remote_auth_modes(
        &mut self,
        mut map_mode: impl FnMut(&str, StacCogAuthMode) -> StacCogAuthMode,
    ) {
        for epoch in &mut self.epochs {
            match &mut epoch.source {
                SavedTimelineEpochSource::LocalSingle { .. } => {}
                SavedTimelineEpochSource::RemoteSingle { remote, .. } => {
                    remote.map_auth_mode(&mut map_mode);
                }
                src @ SavedTimelineEpochSource::BandMath { .. } => {
                    src.for_each_band_asset_mut(|asset| asset.map_remote_auth_mode(&mut map_mode));
                }
            }
        }
    }

    pub(crate) fn band_math_style(&self) -> Option<BandMathStyleSpec> {
        self.band_math_style
            .as_ref()
            .map(SavedBandMathStyle::to_spec)
    }

    pub(crate) fn single_style(&self) -> Option<LayerStyleSpec> {
        self.single_style.as_ref().map(LayerStyleSpec::from)
    }

    pub(crate) fn diff_colormap(&self) -> ColormapId {
        self.diff_colormap.unwrap_or(ColormapId::RdBu)
    }

    pub(super) fn sanitize(&mut self) -> bool {
        self.opacity = clamp_opacity(self.opacity);
        self.recipe_id = self
            .recipe_id
            .take()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        if let Some(bm) = &mut self.band_math_style
            && !bm.sanitize()
        {
            self.band_math_style = None;
        }
        if let Some(style) = &mut self.single_style {
            style.sanitize();
        }
        let required_bm_bands = self
            .band_math_style
            .as_ref()
            .map(|s| s.to_spec().mode.required_bands())
            .or_else(|| {
                self.recipe_id
                    .as_deref()
                    .and_then(find_product_recipe)
                    .map(|r| r.required_roles.len())
            });

        let mut kept = Vec::with_capacity(self.epochs.len());
        let mut index_map: Vec<Option<usize>> = Vec::with_capacity(self.epochs.len());
        for mut ep in std::mem::take(&mut self.epochs) {
            ep.cloud_cover = ep
                .cloud_cover
                .filter(|v| v.is_finite())
                .map(|v| v.clamp(0.0, 100.0));
            let bands_ok = match (&ep.source, required_bm_bands) {
                (SavedTimelineEpochSource::BandMath { bands, .. }, Some(req)) => bands.len() == req,
                _ => true,
            };
            if bands_ok && ep.source.sanitize() {
                let new_idx = kept.len();
                kept.push(ep);
                index_map.push(Some(new_idx));
            } else {
                index_map.push(None);
            }
        }
        self.epochs = kept;
        if self.epochs.is_empty() {
            return false;
        }
        let max_idx = self.epochs.len() - 1;
        let remap = |old_idx: usize| -> usize {
            index_map
                .get(old_idx)
                .and_then(|&opt| opt)
                .unwrap_or_else(|| old_idx.min(max_idx))
        };
        self.active_idx = remap(self.active_idx);
        self.compare = if self.epochs.len() < 2 {
            TimelineCompareMode::Single
        } else {
            match self.compare {
                TimelineCompareMode::Single => TimelineCompareMode::Single,
                TimelineCompareMode::ScalarDiff { ref_idx } => {
                    let r = remap(ref_idx);
                    if r == self.active_idx {
                        TimelineCompareMode::Single
                    } else {
                        TimelineCompareMode::ScalarDiff { ref_idx: r }
                    }
                }
                TimelineCompareMode::CrossFade { ref_idx, blend_t } => {
                    let r = remap(ref_idx);
                    if r == self.active_idx {
                        TimelineCompareMode::Single
                    } else {
                        TimelineCompareMode::CrossFade {
                            ref_idx: r,
                            blend_t: clamp_unit_ratio(blend_t),
                        }
                    }
                }
                TimelineCompareMode::EpochSwipe { ref_idx } => {
                    let r = remap(ref_idx);
                    if r == self.active_idx {
                        TimelineCompareMode::Single
                    } else {
                        TimelineCompareMode::EpochSwipe { ref_idx: r }
                    }
                }
            }
        };
        self.max_cloud_cover = self
            .max_cloud_cover
            .filter(|v| v.is_finite())
            .map(|v| v.clamp(0.0, 100.0));
        sanitize_diff_stretch(&mut self.diff_stretch_min, &mut self.diff_stretch_max);
        self.title = self.title.trim().to_owned();
        if self.title.is_empty() {
            self.title = "Timeline".to_owned();
        }
        true
    }

    pub(crate) fn has_remote_asset(&self) -> bool {
        self.epochs.iter().any(|epoch| match &epoch.source {
            SavedTimelineEpochSource::LocalSingle { .. } => false,
            SavedTimelineEpochSource::RemoteSingle { .. } => true,
            SavedTimelineEpochSource::BandMath { bands, qa } => {
                bands.iter().chain(qa.iter()).any(|src| {
                    matches!(
                        src,
                        SavedBandAssetSource::Remote { .. }
                            | SavedBandAssetSource::DemMosaic { .. }
                    )
                })
            }
        })
    }
}
