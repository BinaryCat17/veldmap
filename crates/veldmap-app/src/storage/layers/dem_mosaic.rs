//! Persisted global virtual DEM mosaic layer entry (`"kind": "dem_mosaic"`).

use serde::{Deserialize, Serialize};

use crate::clamp_opacity;
use crate::layers::{
    DemMosaicPersistEntry, DemMosaicPreset, ReliefStyleSpec, sanitize_dem_mosaic_base_url,
};

use super::super::wire::{SavedReliefStyle, deserialize_lossy_opt};
use super::{default_one_f32, default_true};

/// Persisted global virtual DEM mosaic entry (`"kind": "dem_mosaic"`) shared
/// between `session.json` and portable `.veldmap.json` project files.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct SavedDemMosaicEntry {
    #[serde(deserialize_with = "deserialize_lossy_opt")]
    preset: Option<DemMosaicPreset>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) custom_base_url: Option<String>,
    pub(crate) title: String,
    #[serde(default = "default_true")]
    pub(crate) visible: bool,
    #[serde(default = "default_one_f32")]
    pub(crate) opacity: f32,
    #[serde(default)]
    relief: SavedReliefStyle,
    /// Whether this DEM mosaic acts as an independent Terrain Drape modifier
    /// (pinned strictly above optical/analytical Lenses in `DrawSnapshot`
    /// assembly). Defaults to `true` for global DEM overlays.
    #[serde(default = "default_true")]
    pub(crate) terrain_drape: bool,
}

impl Default for SavedDemMosaicEntry {
    fn default() -> Self {
        Self {
            preset: Some(DemMosaicPreset::CopDemGlo30),
            custom_base_url: None,
            title: DemMosaicPreset::CopDemGlo30.default_title().to_owned(),
            visible: true,
            opacity: 1.0,
            relief: SavedReliefStyle::default(),
            terrain_drape: true,
        }
    }
}

impl SavedDemMosaicEntry {
    /// Construct a curated starter Terrain Drape entry (`Hillshade Multiply`)
    /// for `preset` at the given `opacity`.
    pub(crate) fn starter_terrain_drape(preset: DemMosaicPreset, opacity: f32) -> Self {
        let relief = ReliefStyleSpec {
            mode: Some(crate::terrain::ReliefMode::Hillshade),
            blend_mode: Some(crate::terrain::ReliefBlendMode::Multiply),
            ..ReliefStyleSpec::default()
        };
        Self {
            preset: Some(preset),
            custom_base_url: None,
            title: preset.default_title().to_owned(),
            visible: true,
            opacity: clamp_opacity(opacity),
            relief: SavedReliefStyle::from(&relief),
            terrain_drape: true,
        }
    }

    pub(crate) fn from_persist(entry: DemMosaicPersistEntry) -> Self {
        let custom_base_url =
            sanitize_dem_mosaic_base_url(entry.custom_base_url.as_deref(), entry.preset);
        Self {
            preset: Some(entry.preset),
            custom_base_url,
            title: entry.title,
            visible: entry.visible,
            opacity: clamp_opacity(entry.opacity),
            relief: SavedReliefStyle::from(&entry.relief),
            terrain_drape: entry.terrain_drape,
        }
    }

    pub(crate) fn preset(&self) -> DemMosaicPreset {
        self.preset.unwrap_or(DemMosaicPreset::CopDemGlo30)
    }

    pub(crate) fn relief(&self) -> ReliefStyleSpec {
        ReliefStyleSpec::from(&self.relief)
    }

    pub(super) fn sanitize(&mut self) -> bool {
        let preset = self.preset();
        self.preset = Some(preset);
        self.opacity = clamp_opacity(self.opacity);
        self.title = self.title.trim().to_owned();
        if self.title.is_empty() {
            self.title = preset.default_title().to_owned();
        }
        self.custom_base_url =
            sanitize_dem_mosaic_base_url(self.custom_base_url.as_deref(), preset);
        self.relief.sanitize();
        true
    }
}
