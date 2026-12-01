//! Persisted live catalog-backed Sentinel-2 L2A temporal mosaic entry
//! (`"kind": "catalog_mosaic"`).

use serde::{Deserialize, Serialize};

use crate::colormap::ColormapId;
use crate::layers::{
    BandMathStyleSpec, CatalogMosaicCompareMode, CatalogMosaicLens, CatalogMosaicPersistEntry,
    DEFAULT_MOSAIC_MAX_CLOUD_COVER, TimelineDiffStyle,
};
use crate::{clamp_opacity, clamp_unit_ratio};

use super::super::wire::{SavedBandMathStyle, deserialize_lossy_opt};
use super::{
    default_diff_max, default_diff_min, default_one_f32, default_true, sanitize_diff_stretch,
};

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
    lens: Option<CatalogMosaicLens>,
    #[serde(default = "default_true")]
    pub(crate) visible: bool,
    #[serde(default = "default_one_f32")]
    pub(crate) opacity: f32,
    #[serde(default = "default_max_cloud_cover")]
    pub(crate) max_cloud_cover: f32,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    compare: Option<CatalogMosaicCompareMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) style: Option<SavedBandMathStyle>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    pub(super) diff_colormap: Option<ColormapId>,
    #[serde(default)]
    pub(crate) diff_invert_colormap: bool,
    #[serde(default = "default_diff_min")]
    pub(crate) diff_stretch_min: f64,
    #[serde(default = "default_diff_max")]
    pub(crate) diff_stretch_max: f64,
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
            diff_colormap: Some(ColormapId::RdBu),
            diff_invert_colormap: false,
            diff_stretch_min: -0.5,
            diff_stretch_max: 0.5,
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
        let recipe = veldmap_core::domain::find_product_recipe(lens.physical_recipe_id());
        let (diff_stretch_min, diff_stretch_max) = recipe
            .as_ref()
            .and_then(|r| r.diff_range())
            .map(|(lo, hi)| (f64::from(lo), f64::from(hi)))
            .unwrap_or((-0.5, 0.5));
        let diff_colormap = recipe
            .as_ref()
            .and_then(|r| r.diff_colormap())
            .map(crate::band_math::colormap_id_from_name)
            .unwrap_or(ColormapId::RdBu);
        Self {
            title: title.into(),
            sensor_profile_id: Some("sentinel-2-l2a".to_owned()),
            lens: Some(lens),
            visible: true,
            opacity: 1.0,
            max_cloud_cover: max_cloud_cover.clamp(0.0, 100.0),
            compare: Some(CatalogMosaicCompareMode::Single),
            style: None,
            diff_colormap: Some(diff_colormap),
            diff_invert_colormap: false,
            diff_stretch_min,
            diff_stretch_max,
        }
    }

    pub(super) fn from_persist(entry: CatalogMosaicPersistEntry) -> Self {
        Self {
            title: entry.title,
            sensor_profile_id: entry.sensor_profile_id,
            lens: Some(entry.lens),
            visible: entry.visible,
            opacity: clamp_opacity(entry.opacity),
            max_cloud_cover: entry.max_cloud_cover,
            compare: Some(entry.compare),
            style: Some(SavedBandMathStyle::from(&entry.style)),
            diff_colormap: Some(entry.diff_colormap),
            diff_invert_colormap: entry.diff_invert_colormap,
            diff_stretch_min: entry.diff_stretch_min,
            diff_stretch_max: entry.diff_stretch_max,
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

    pub(crate) fn style(&self) -> Option<BandMathStyleSpec> {
        self.style.as_ref().map(SavedBandMathStyle::to_spec)
    }

    pub(crate) fn diff_style(&self) -> TimelineDiffStyle {
        TimelineDiffStyle {
            colormap: self.diff_colormap.unwrap_or(ColormapId::RdBu),
            invert_colormap: self.diff_invert_colormap,
            stretch_min: self.diff_stretch_min,
            stretch_max: self.diff_stretch_max,
        }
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
        if let Some(style) = &mut self.style
            && !style.sanitize()
        {
            self.style = None;
        }
        sanitize_diff_stretch(&mut self.diff_stretch_min, &mut self.diff_stretch_max);
        self.title = self.title.trim().to_owned();
        if self.title.is_empty() {
            self.title = "Sentinel-2 L2A Live Mosaic".to_owned();
        }
        true
    }
}
