//! Persisted global virtual DEM mosaic layer entry (`"kind": "dem_mosaic"`).

use serde::{Deserialize, Serialize};

use crate::clamp_opacity;

use super::super::dem_mosaic::{DemMosaicPreset, sanitize_dem_mosaic_base_url};
use super::super::style::ReliefStyleSpec;
use super::{default_one_f32, default_true, is_default_opacity, is_true};

/// Persisted global virtual DEM mosaic entry (`"kind": "dem_mosaic"`) shared
/// between `session.json` and portable `.veldmap.json` project files.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct SavedDemMosaicEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) preset: Option<DemMosaicPreset>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) custom_base_url: Option<String>,
    pub(crate) title: String,
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub(crate) visible: bool,
    #[serde(
        default = "default_one_f32",
        skip_serializing_if = "is_default_opacity"
    )]
    pub(crate) opacity: f32,
    #[serde(default, skip_serializing_if = "ReliefStyleSpec::is_default")]
    pub(crate) relief: ReliefStyleSpec,
    /// Whether this DEM mosaic acts as an independent Terrain Drape modifier
    /// (pinned strictly above optical/analytical Lenses in `DrawSnapshot`
    /// assembly). Defaults to `true` for global DEM overlays.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub(crate) terrain_drape: bool,
}

impl Default for SavedDemMosaicEntry {
    fn default() -> Self {
        Self {
            id: None,
            preset: Some(DemMosaicPreset::CopDemGlo30),
            custom_base_url: None,
            title: DemMosaicPreset::CopDemGlo30.default_title().to_owned(),
            visible: true,
            opacity: 1.0,
            relief: ReliefStyleSpec::default(),
            terrain_drape: true,
        }
    }
}

impl SavedDemMosaicEntry {
    pub(crate) fn preset(&self) -> DemMosaicPreset {
        self.preset.unwrap_or(DemMosaicPreset::CopDemGlo30)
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
