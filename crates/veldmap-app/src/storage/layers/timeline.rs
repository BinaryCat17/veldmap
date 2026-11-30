//! Persisted multi-temporal `Timeline` entries (`SavedTimelineEpochSource`,
//! `SavedTimelineEpoch`, `SavedTimelineCompareMode`, `SavedTimelineEntry`).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::colormap::ColormapId;
use crate::layers::{
    BandMathPreset, BandMathStyleSpec, CrsOverride, LayerStyleSpec, StacCogAuthMode,
    TimelineCompareMode, TimelineEpochPersistSource, TimelinePersistEntry,
};
use crate::{clamp_opacity, clamp_unit_ratio};

use super::super::wire::{
    OpaqueCrsOverride, SavedBandMathStyle, SavedLayerStyle, WireBandMathPreset, WireColormapId,
    deserialize_lossy_opt,
};
use super::band_math::SavedBandAssetSource;
use super::remote::SavedRemoteAssetRef;
use super::{default_one_f32, default_true};

/// Saved epoch source inside [`SavedTimelineEpoch`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub(crate) enum SavedTimelineEpochSource {
    LocalSingle {
        path: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        crs_override: Option<OpaqueCrsOverride>,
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
        scl: Option<SavedBandAssetSource>,
    },
}

impl SavedTimelineEpochSource {
    pub(super) fn from_persist(src: &TimelineEpochPersistSource) -> Self {
        match src {
            TimelineEpochPersistSource::LocalSingle { path, crs_override } => Self::LocalSingle {
                path: path.clone(),
                crs_override: crs_override.as_ref().map(OpaqueCrsOverride::from),
            },
            TimelineEpochPersistSource::RemoteSingle { remote, is_scl } => Self::RemoteSingle {
                remote: SavedRemoteAssetRef::from_persist(remote),
                is_scl: *is_scl,
            },
            TimelineEpochPersistSource::BandMath { bands, scl } => Self::BandMath {
                bands: bands
                    .iter()
                    .map(SavedBandAssetSource::from_persist)
                    .collect(),
                scl: scl.as_ref().map(SavedBandAssetSource::from_persist),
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
        if let Self::BandMath { bands, scl } = self {
            for src in bands.iter_mut().chain(scl.iter_mut()) {
                f(src);
            }
        }
    }

    fn sanitize(&mut self) -> bool {
        match self {
            Self::LocalSingle { path, .. } => !path.as_os_str().is_empty(),
            Self::RemoteSingle { remote, .. } => remote.sanitize(),
            Self::BandMath { bands, scl } => {
                if bands.is_empty() || !bands.iter_mut().all(SavedBandAssetSource::sanitize) {
                    return false;
                }
                if let Some(s) = scl
                    && !s.sanitize()
                {
                    *scl = None;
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

/// Wire representation of [`TimelineCompareMode`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub(crate) enum SavedTimelineCompareMode {
    #[default]
    Single,
    ScalarDiff {
        ref_idx: usize,
    },
    CrossFade {
        ref_idx: usize,
        blend_t: f32,
    },
    EpochSwipe {
        ref_idx: usize,
    },
}

impl From<TimelineCompareMode> for SavedTimelineCompareMode {
    fn from(m: TimelineCompareMode) -> Self {
        match m {
            TimelineCompareMode::Single => Self::Single,
            TimelineCompareMode::ScalarDiff { ref_idx } => Self::ScalarDiff { ref_idx },
            TimelineCompareMode::CrossFade { ref_idx, blend_t } => {
                Self::CrossFade { ref_idx, blend_t }
            }
            TimelineCompareMode::EpochSwipe { ref_idx } => Self::EpochSwipe { ref_idx },
        }
    }
}

impl From<SavedTimelineCompareMode> for TimelineCompareMode {
    fn from(m: SavedTimelineCompareMode) -> Self {
        match m {
            SavedTimelineCompareMode::Single => Self::Single,
            SavedTimelineCompareMode::ScalarDiff { ref_idx } => Self::ScalarDiff { ref_idx },
            SavedTimelineCompareMode::CrossFade { ref_idx, blend_t } => Self::CrossFade {
                ref_idx,
                blend_t: clamp_unit_ratio(blend_t),
            },
            SavedTimelineCompareMode::EpochSwipe { ref_idx } => Self::EpochSwipe { ref_idx },
        }
    }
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
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    pub(super) recipe_preset: Option<WireBandMathPreset>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) band_math_style: Option<SavedBandMathStyle>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) single_style: Option<SavedLayerStyle>,
    #[serde(default)]
    pub(crate) active_idx: usize,
    #[serde(default)]
    pub(crate) compare: SavedTimelineCompareMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) max_cloud_cover: Option<f32>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    pub(super) diff_colormap: Option<WireColormapId>,
    #[serde(default)]
    pub(crate) diff_invert_colormap: bool,
    #[serde(default = "default_diff_min")]
    pub(crate) diff_stretch_min: f64,
    #[serde(default = "default_diff_max")]
    pub(crate) diff_stretch_max: f64,
}

fn default_diff_min() -> f64 {
    -0.5
}

fn default_diff_max() -> f64 {
    0.5
}

impl Default for SavedTimelineEntry {
    fn default() -> Self {
        Self {
            title: String::new(),
            visible: true,
            opacity: 1.0,
            epochs: Vec::new(),
            recipe_preset: None,
            band_math_style: None,
            single_style: None,
            active_idx: 0,
            compare: SavedTimelineCompareMode::Single,
            max_cloud_cover: None,
            diff_colormap: Some(WireColormapId::RdBu),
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
            recipe_preset: entry.recipe_preset.map(WireBandMathPreset::from),
            band_math_style: entry.band_math_style.as_ref().map(SavedBandMathStyle::from),
            single_style: entry.single_style.as_ref().map(SavedLayerStyle::from),
            active_idx: entry.active_idx,
            compare: SavedTimelineCompareMode::from(entry.compare),
            max_cloud_cover: entry.max_cloud_cover,
            diff_colormap: Some(WireColormapId::from(entry.diff_colormap)),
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

    pub(crate) fn recipe_preset(&self) -> Option<BandMathPreset> {
        self.recipe_preset.map(BandMathPreset::from)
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
        self.diff_colormap
            .map_or(ColormapId::RdBu, ColormapId::from)
    }

    pub(super) fn sanitize(&mut self) -> bool {
        self.opacity = clamp_opacity(self.opacity);
        if let Some(bm) = &mut self.band_math_style {
            bm.sanitize();
        }
        if let Some(style) = &mut self.single_style {
            style.sanitize();
        }
        let required_bm_bands = self
            .band_math_style
            .as_ref()
            .map(|s| s.to_spec().formula.required_bands())
            .or_else(|| {
                self.recipe_preset
                    .map(|p| BandMathPreset::from(p).formula().required_bands())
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
            SavedTimelineCompareMode::Single
        } else {
            match self.compare {
                SavedTimelineCompareMode::Single => SavedTimelineCompareMode::Single,
                SavedTimelineCompareMode::ScalarDiff { ref_idx } => {
                    let r = remap(ref_idx);
                    if r == self.active_idx {
                        SavedTimelineCompareMode::Single
                    } else {
                        SavedTimelineCompareMode::ScalarDiff { ref_idx: r }
                    }
                }
                SavedTimelineCompareMode::CrossFade { ref_idx, blend_t } => {
                    let r = remap(ref_idx);
                    if r == self.active_idx {
                        SavedTimelineCompareMode::Single
                    } else {
                        SavedTimelineCompareMode::CrossFade {
                            ref_idx: r,
                            blend_t: clamp_unit_ratio(blend_t),
                        }
                    }
                }
                SavedTimelineCompareMode::EpochSwipe { ref_idx } => {
                    let r = remap(ref_idx);
                    if r == self.active_idx {
                        SavedTimelineCompareMode::Single
                    } else {
                        SavedTimelineCompareMode::EpochSwipe { ref_idx: r }
                    }
                }
            }
        };
        self.max_cloud_cover = self
            .max_cloud_cover
            .filter(|v| v.is_finite())
            .map(|v| v.clamp(0.0, 100.0));
        if !self.diff_stretch_min.is_finite()
            || !self.diff_stretch_max.is_finite()
            || (self.diff_stretch_max - self.diff_stretch_min).abs() <= 1e-12
        {
            self.diff_stretch_min = -0.5;
            self.diff_stretch_max = 0.5;
        } else if self.diff_stretch_min > self.diff_stretch_max {
            std::mem::swap(&mut self.diff_stretch_min, &mut self.diff_stretch_max);
        }
        if self.title.trim().is_empty() {
            self.title = "Timeline".to_owned();
        }
        true
    }
}
