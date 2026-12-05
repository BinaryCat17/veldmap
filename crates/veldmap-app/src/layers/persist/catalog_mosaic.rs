//! Persisted live catalog-backed Sentinel-2 L2A temporal mosaic entry
//! (`"kind": "catalog_mosaic"`).

use serde::{Deserialize, Serialize};

use crate::{clamp_opacity, clamp_unit_ratio};

use super::super::band_math::BandMathStyleSpec;
use super::super::mosaic::{
    CatalogMosaicCompareMode, CatalogMosaicLens, DEFAULT_MOSAIC_MAX_CLOUD_COVER,
};
use super::super::timeline::TimelineDiffStyle;
use super::{SavedDiffStyle, default_one_f32, default_true, is_default_opacity, is_true};

fn default_max_cloud_cover() -> f32 {
    DEFAULT_MOSAIC_MAX_CLOUD_COVER
}

fn is_default_max_cloud_cover(v: &f32) -> bool {
    (*v - DEFAULT_MOSAIC_MAX_CLOUD_COVER).abs() <= 1e-4
}

fn is_default_lens(lens: &Option<CatalogMosaicLens>) -> bool {
    matches!(lens, None | Some(CatalogMosaicLens::TrueColor))
}

fn is_default_compare(compare: &Option<CatalogMosaicCompareMode>) -> bool {
    matches!(compare, None | Some(CatalogMosaicCompareMode::Single))
}

/// Persisted live `CatalogTemporalMosaic` entry (`"kind": "catalog_mosaic"`)
/// shared between `session.json` and portable `.veldmap.json` project files.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct SavedCatalogMosaicEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) id: Option<String>,
    pub(crate) title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) sensor_profile_id: Option<String>,
    #[serde(default, skip_serializing_if = "is_default_lens")]
    pub(crate) lens: Option<CatalogMosaicLens>,
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub(crate) visible: bool,
    #[serde(
        default = "default_one_f32",
        skip_serializing_if = "is_default_opacity"
    )]
    pub(crate) opacity: f32,
    #[serde(
        default = "default_max_cloud_cover",
        skip_serializing_if = "is_default_max_cloud_cover"
    )]
    pub(crate) max_cloud_cover: f32,
    #[serde(default, skip_serializing_if = "is_default_compare")]
    pub(crate) compare: Option<CatalogMosaicCompareMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) style: Option<BandMathStyleSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) qa_snow_user_overridden: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) diff: Option<SavedDiffStyle>,
}

impl Default for SavedCatalogMosaicEntry {
    fn default() -> Self {
        Self {
            id: None,
            title: "Sentinel-2 L2A Live Mosaic".to_owned(),
            sensor_profile_id: None,
            lens: None,
            visible: true,
            opacity: 1.0,
            max_cloud_cover: DEFAULT_MOSAIC_MAX_CLOUD_COVER,
            compare: None,
            style: None,
            qa_snow_user_overridden: None,
            diff: None,
        }
    }
}

impl SavedCatalogMosaicEntry {
    pub(crate) fn lens(&self) -> CatalogMosaicLens {
        self.lens.clone().unwrap_or(CatalogMosaicLens::TrueColor)
    }

    pub(crate) fn compare(&self) -> CatalogMosaicCompareMode {
        match self.compare.unwrap_or(CatalogMosaicCompareMode::Single) {
            CatalogMosaicCompareMode::CrossFade { blend_t } => {
                CatalogMosaicCompareMode::CrossFade {
                    blend_t: clamp_unit_ratio(blend_t),
                }
            }
            other => other,
        }
    }

    pub(crate) fn diff_style(&self) -> Option<TimelineDiffStyle> {
        self.diff.map(SavedDiffStyle::to_domain)
    }

    pub(super) fn sanitize(&mut self) -> bool {
        self.sensor_profile_id = self
            .sensor_profile_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let lens = self.lens();
        self.lens = (lens != CatalogMosaicLens::TrueColor).then_some(lens);
        self.opacity = clamp_opacity(self.opacity);
        self.max_cloud_cover = if self.max_cloud_cover.is_finite() {
            self.max_cloud_cover.clamp(0.0, 100.0)
        } else {
            DEFAULT_MOSAIC_MAX_CLOUD_COVER
        };
        let compare = self.compare();
        self.compare = (compare != CatalogMosaicCompareMode::Single).then_some(compare);
        if let Some(style) = &mut self.style {
            style.sanitize();
        }
        if let Some(diff) = &mut self.diff {
            diff.sanitize();
        }
        if self.qa_snow_user_overridden == Some(false) {
            self.qa_snow_user_overridden = None;
        }
        self.title = self.title.trim().to_owned();
        if self.title.is_empty() {
            self.title = "Sentinel-2 L2A Live Mosaic".to_owned();
        }
        true
    }
}
