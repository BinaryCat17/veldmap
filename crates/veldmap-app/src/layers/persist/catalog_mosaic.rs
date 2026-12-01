//! Persisted live catalog-backed Sentinel-2 L2A temporal mosaic entry
//! (`"kind": "catalog_mosaic"`).

use serde::{Deserialize, Serialize};
use veldmap_storage::wire::deserialize_lossy_opt;

use crate::{clamp_opacity, clamp_unit_ratio};

use super::super::band_math::{BandMathStyleSpec, default_diff_style_for_recipe};
use super::super::mosaic::{
    CatalogMosaicCompareMode, CatalogMosaicLens, DEFAULT_MOSAIC_MAX_CLOUD_COVER,
};
use super::super::timeline::TimelineDiffStyle;
use super::{SavedDiffStyle, default_one_f32, default_true};

fn default_max_cloud_cover() -> f32 {
    DEFAULT_MOSAIC_MAX_CLOUD_COVER
}

/// Persisted live `CatalogTemporalMosaic` entry (`"kind": "catalog_mosaic"`)
/// shared between `session.json` and portable `.veldmap.json` project files.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct SavedCatalogMosaicEntry {
    pub(crate) title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) sensor_profile_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    pub(crate) lens: Option<CatalogMosaicLens>,
    #[serde(default = "default_true")]
    pub(crate) visible: bool,
    #[serde(default = "default_one_f32")]
    pub(crate) opacity: f32,
    #[serde(default = "default_max_cloud_cover")]
    pub(crate) max_cloud_cover: f32,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    pub(crate) compare: Option<CatalogMosaicCompareMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) style: Option<BandMathStyleSpec>,
    #[serde(flatten)]
    pub(crate) diff: SavedDiffStyle,
}

impl Default for SavedCatalogMosaicEntry {
    fn default() -> Self {
        Self {
            title: "Sentinel-2 L2A Live Mosaic".to_owned(),
            sensor_profile_id: None,
            lens: Some(CatalogMosaicLens::TrueColor),
            visible: true,
            opacity: 1.0,
            max_cloud_cover: DEFAULT_MOSAIC_MAX_CLOUD_COVER,
            compare: Some(CatalogMosaicCompareMode::Single),
            style: None,
            diff: SavedDiffStyle::default(),
        }
    }
}

impl SavedCatalogMosaicEntry {
    /// Construct a normalized starter entry for a given [`CatalogMosaicLens`]
    /// using the target [`ProductRecipe`](veldmap_core::domain::ProductRecipe)'s
    /// declared temporal difference scale and colormap.
    pub(crate) fn for_lens(
        title: impl Into<String>,
        lens: CatalogMosaicLens,
        max_cloud_cover: f32,
    ) -> Self {
        let diff = default_diff_style_for_recipe(Some(lens.physical_recipe_id()));
        Self {
            title: title.into(),
            sensor_profile_id: Some("sentinel-2-l2a".to_owned()),
            lens: Some(lens),
            visible: true,
            opacity: 1.0,
            max_cloud_cover: max_cloud_cover.clamp(0.0, 100.0),
            compare: Some(CatalogMosaicCompareMode::Single),
            style: None,
            diff: SavedDiffStyle::from_domain(diff),
        }
    }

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

    pub(crate) fn diff_style(&self) -> TimelineDiffStyle {
        self.diff.to_domain()
    }

    pub(super) fn sanitize(&mut self) -> bool {
        self.sensor_profile_id = self
            .sensor_profile_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let lens = self.lens();
        self.lens = Some(lens);
        self.opacity = clamp_opacity(self.opacity);
        self.max_cloud_cover = if self.max_cloud_cover.is_finite() {
            self.max_cloud_cover.clamp(0.0, 100.0)
        } else {
            DEFAULT_MOSAIC_MAX_CLOUD_COVER
        };
        self.compare = Some(self.compare());
        if let Some(style) = &mut self.style {
            style.sanitize();
        }
        self.diff.sanitize();
        self.title = self.title.trim().to_owned();
        if self.title.is_empty() {
            self.title = "Sentinel-2 L2A Live Mosaic".to_owned();
        }
        true
    }
}
