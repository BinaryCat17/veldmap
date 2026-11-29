//! Persisted global virtual DEM mosaic layer entry (`"kind": "dem_mosaic"`).

use serde::{Deserialize, Serialize};
use veldmap_net::sanitize_url_for_persistence;

use crate::clamp_opacity;
use crate::layers::{DemMosaicPersistEntry, DemMosaicPreset, ReliefStyleSpec};

use super::super::wire::{SavedReliefStyle, WireDemMosaicPreset, deserialize_lossy_opt};
use super::{default_one_f32, default_true};

/// Persisted global virtual DEM mosaic entry (`"kind": "dem_mosaic"`) shared
/// between `session.json` and portable `.veldmap.json` project files.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct SavedDemMosaicEntry {
    #[serde(deserialize_with = "deserialize_lossy_opt")]
    preset: Option<WireDemMosaicPreset>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) custom_base_url: Option<String>,
    pub(crate) title: String,
    #[serde(default = "default_true")]
    pub(crate) visible: bool,
    #[serde(default = "default_one_f32")]
    pub(crate) opacity: f32,
    #[serde(default)]
    relief: SavedReliefStyle,
}

impl Default for SavedDemMosaicEntry {
    fn default() -> Self {
        Self {
            preset: Some(WireDemMosaicPreset::CopDemGlo30),
            custom_base_url: None,
            title: DemMosaicPreset::CopDemGlo30.default_title().to_owned(),
            visible: true,
            opacity: 1.0,
            relief: SavedReliefStyle::default(),
        }
    }
}

impl SavedDemMosaicEntry {
    pub(crate) fn from_persist(entry: DemMosaicPersistEntry) -> Self {
        let custom_base_url = entry
            .custom_base_url
            .as_deref()
            .and_then(sanitize_url_for_persistence)
            .map(|u| u.trim_end_matches('/').to_owned())
            .filter(|u| !u.is_empty() && u != entry.preset.default_base_url());
        Self {
            preset: Some(WireDemMosaicPreset::from(entry.preset)),
            custom_base_url,
            title: entry.title,
            visible: entry.visible,
            opacity: clamp_opacity(entry.opacity),
            relief: SavedReliefStyle::from(&entry.relief),
        }
    }

    pub(crate) fn preset(&self) -> DemMosaicPreset {
        self.preset
            .map(DemMosaicPreset::from)
            .unwrap_or(DemMosaicPreset::CopDemGlo30)
    }

    pub(crate) fn relief(&self) -> ReliefStyleSpec {
        ReliefStyleSpec::from(&self.relief)
    }

    pub(super) fn sanitize(&mut self) -> bool {
        let preset = self.preset();
        self.preset = Some(WireDemMosaicPreset::from(preset));
        self.opacity = clamp_opacity(self.opacity);
        self.title = self.title.trim().to_owned();
        if self.title.is_empty() {
            self.title = preset.default_title().to_owned();
        }
        self.custom_base_url = self
            .custom_base_url
            .as_deref()
            .and_then(sanitize_url_for_persistence)
            .map(|u| u.trim_end_matches('/').to_owned())
            .filter(|u| !u.is_empty() && u != preset.default_base_url());
        self.relief.sanitize();
        true
    }
}
