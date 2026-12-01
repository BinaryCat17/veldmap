//! Persisted multi-temporal `Timeline` entries (`SavedTimelineEpochSource`,
//! `SavedTimelineEpoch`, `SavedTimelineEntry`).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use veldmap_core::domain::find_product_recipe;
use veldmap_storage::wire::{deserialize_lossy_opt, deserialize_lossy_tagged_default};

use crate::{clamp_opacity, clamp_unit_ratio};

use super::super::asset::StacCogAuthMode;
use super::super::band_math::BandMathStyleSpec;
use super::super::crs_override::CrsOverride;
use super::super::style::LayerStyleSpec;
use super::super::timeline::TimelineCompareMode;
use super::band_math::SavedBandAssetSource;
use super::remote::SavedRemoteAssetRef;
use super::{SavedDiffStyle, default_one_f32, default_true};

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
        crs_override: Option<CrsOverride>,
    },
    RemoteSingle {
        #[serde(flatten)]
        remote: SavedRemoteAssetRef,
    },
    BandMath {
        bands: Vec<SavedBandAssetSource>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        qa: Option<SavedBandAssetSource>,
    },
}

impl SavedTimelineEpochSource {
    pub(crate) fn local_crs_override(&self) -> Option<CrsOverride> {
        match self {
            Self::LocalSingle { crs_override, .. } => crs_override.clone(),
            Self::RemoteSingle { .. } | Self::BandMath { .. } => None,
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
            Self::RemoteSingle { remote } => remote.sanitize(),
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
    pub(crate) band_math_style: Option<BandMathStyleSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) single_style: Option<LayerStyleSpec>,
    #[serde(default)]
    pub(crate) active_idx: usize,
    #[serde(default, deserialize_with = "deserialize_lossy_tagged_default")]
    pub(crate) compare: TimelineCompareMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) max_cloud_cover: Option<f32>,
    #[serde(flatten)]
    pub(crate) diff: SavedDiffStyle,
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
            diff: SavedDiffStyle::default(),
        }
    }
}

impl SavedTimelineEntry {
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
                SavedTimelineEpochSource::RemoteSingle { remote } => {
                    remote.map_auth_mode(&mut map_mode);
                }
                src @ SavedTimelineEpochSource::BandMath { .. } => {
                    src.for_each_band_asset_mut(|asset| asset.map_remote_auth_mode(&mut map_mode));
                }
            }
        }
    }

    pub(super) fn sanitize(&mut self) -> bool {
        self.opacity = clamp_opacity(self.opacity);
        self.recipe_id = self
            .recipe_id
            .take()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        if let Some(bm) = &mut self.band_math_style {
            bm.sanitize();
        }
        if let Some(style) = &mut self.single_style {
            style.sanitize();
        }
        let required_bm_bands = self
            .band_math_style
            .as_ref()
            .map(|s| s.mode.required_bands())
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
        self.diff.sanitize();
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
