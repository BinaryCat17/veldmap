//! Pass-2 transparent `WebMercator` XYZ tile overlay models and CRUD / BYOK
//! spec lifecycle methods on [`TileStreamManager`].

use veldmap_core::tile::SourceId;
use veldmap_net::{
    CustomBasemapConfig, LiveBasemapSpec, NetError, sanitize_xyz_url_template_for_persistence,
};

use super::manager::TileStreamManager;
use super::{
    LiveStreamStatus, XyzOverlayEdit, XyzOverlayId, XyzOverlayMutation, XyzOverlaySummary,
};
use crate::clamp_opacity;
use crate::storage::session::SavedXyzOverlayEntry;
use crate::storage::settings::{
    CUSTOM_MAX_LEVEL_RANGE, XyzProfile, XyzSettings, resolve_xyz_overlay_api_key,
};

/// Specification used to add a Pass-2 transparent XYZ tile overlay into
/// [`TileStreamManager`].
#[derive(Clone, Debug)]
pub(crate) struct XyzOverlayOpenSpec {
    pub(crate) profile_name: Option<String>,
    pub(crate) name: String,
    pub(crate) url_template: String,
    pub(crate) tms_flip_y: bool,
    pub(crate) max_level: u8,
    pub(crate) attribution: String,
    pub(crate) visible: bool,
    pub(crate) opacity: f32,
}

impl XyzOverlayOpenSpec {
    /// Construct an overlay open spec from a named BYOK [`XyzProfile`].
    pub(crate) fn from_profile(profile: &XyzProfile) -> Self {
        Self {
            profile_name: Some(profile.name.clone()),
            name: profile.name.clone(),
            url_template: profile.url_template.clone(),
            tms_flip_y: profile.tms_flip_y,
            max_level: profile.max_level,
            attribution: profile.attribution.clone(),
            visible: true,
            opacity: 1.0,
        }
    }

    /// Construct an overlay open spec from a persisted [`SavedXyzOverlayEntry`].
    pub(crate) fn from_saved(entry: &SavedXyzOverlayEntry) -> Self {
        Self {
            profile_name: entry.profile_name.clone(),
            name: entry.name.clone(),
            url_template: entry.url_template.clone(),
            tms_flip_y: entry.tms_flip_y,
            max_level: entry.max_level,
            attribution: entry.attribution.clone(),
            visible: entry.visible,
            opacity: entry.opacity,
        }
    }
}

/// Active Pass-2 transparent `WebMercator` XYZ tile overlay owned by
/// [`TileStreamManager`].
pub(super) struct XyzOverlayLayer {
    pub(super) id: XyzOverlayId,
    pub(super) profile_name: Option<String>,
    pub(super) name: String,
    /// Template-sanitized URL (never embeds literal `user:pass@` or query
    /// secrets; preserves `{key}`/`{api_key}` placeholders).
    pub(super) url_template: String,
    pub(super) tms_flip_y: bool,
    pub(super) max_level: u8,
    pub(super) attribution: String,
    pub(super) visible: bool,
    pub(super) opacity: f32,
    /// Pending live spec (retained across Offline Mode startup so
    /// [`TileStreamManager::attach_net`] activates overlays seamlessly).
    pub(super) pending_spec: Option<LiveBasemapSpec>,
    /// Active live spec registered in `live_pipeline` (`None` when
    /// `live_pipeline` is unavailable or `url_template` is invalid).
    pub(super) active_spec: Option<LiveBasemapSpec>,
    pub(super) config_error: Option<String>,
    pub(super) observed_tile_bytes: usize,
}

impl XyzOverlayLayer {
    fn build_spec(&self, xyz_settings: &XyzSettings) -> Result<LiveBasemapSpec, NetError> {
        let api_key = resolve_xyz_overlay_api_key(
            &self.url_template,
            self.profile_name.as_deref(),
            xyz_settings,
        );
        LiveBasemapSpec::custom(CustomBasemapConfig {
            name: &self.name,
            url_template: &self.url_template,
            api_key,
            tms_flip_y: self.tms_flip_y,
            max_level: self.max_level,
            attribution: &self.attribution,
        })
        .map(|spec| spec.with_pin_root(false).with_premultiplied_alpha(true))
    }

    fn to_saved_entry(&self) -> SavedXyzOverlayEntry {
        let mut entry = SavedXyzOverlayEntry {
            profile_name: self.profile_name.clone(),
            name: self.name.clone(),
            url_template: self.url_template.clone(),
            tms_flip_y: self.tms_flip_y,
            max_level: self.max_level,
            attribution: self.attribution.clone(),
            visible: self.visible,
            opacity: self.opacity,
        };
        let _ = entry.sanitize();
        entry
    }
}

impl TileStreamManager {
    /// Whether at least one visible Pass-2 transparent XYZ overlay has an
    /// active live spec.
    pub(crate) fn has_active_xyz_overlays(&self) -> bool {
        self.xyz_overlays
            .iter()
            .any(|ov| ov.visible && ov.active_spec.is_some())
    }

    /// Number of configured Pass-2 transparent XYZ overlay layers.
    pub(crate) fn xyz_overlay_count(&self) -> usize {
        self.xyz_overlays.len()
    }

    /// Build presentation-only UI summaries for all Pass-2 transparent XYZ
    /// overlays in bottom-to-top stacking order, each with its own isolated
    /// per-source streaming status.
    pub(crate) fn xyz_overlay_summaries(&self) -> Vec<XyzOverlaySummary> {
        self.xyz_overlays
            .iter()
            .map(|ov| {
                let status = match (&self.live_pipeline, &ov.active_spec) {
                    (Some(pipeline), Some(spec)) => {
                        LiveStreamStatus::from(pipeline.status_for_source(spec.source_id()))
                    }
                    _ => LiveStreamStatus::default(),
                };
                XyzOverlaySummary {
                    id: ov.id,
                    profile_name: ov.profile_name.clone(),
                    name: ov.name.clone(),
                    attribution: ov
                        .active_spec
                        .as_ref()
                        .map(|s| s.attribution().to_owned())
                        .unwrap_or_else(|| ov.attribution.clone()),
                    max_level: ov.max_level,
                    visible: ov.visible,
                    opacity: ov.opacity,
                    status,
                    config_error: ov.config_error.clone(),
                    offline_mode: self.offline_mode,
                    streaming_paused: self.streaming_paused,
                }
            })
            .collect()
    }

    /// Collect secret-free persisted entries for all Pass-2 transparent XYZ
    /// overlays (for `session.json` and portable `.veldmap.json`).
    pub(crate) fn saved_xyz_overlays(&self) -> Vec<SavedXyzOverlayEntry> {
        self.xyz_overlays
            .iter()
            .map(XyzOverlayLayer::to_saved_entry)
            .collect()
    }

    /// Add a Pass-2 transparent XYZ tile overlay, template-sanitizing its URL
    /// and resolving any private BYOK `api_key` from `xyz_settings` with origin
    /// fencing.
    pub(crate) fn add_xyz_overlay(
        &mut self,
        open: XyzOverlayOpenSpec,
        xyz_settings: &XyzSettings,
    ) -> XyzOverlayId {
        let id = XyzOverlayId(self.next_xyz_overlay_id);
        self.next_xyz_overlay_id = self.next_xyz_overlay_id.wrapping_add(1).max(1);

        let sanitized_url = sanitize_xyz_url_template_for_persistence(&open.url_template)
            .unwrap_or_else(|| open.url_template.trim().to_owned());
        let profile_name = open
            .profile_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let name = {
            let trimmed = open.name.trim();
            if trimmed.is_empty() {
                profile_name
                    .clone()
                    .unwrap_or_else(|| "XYZ Overlay".to_owned())
            } else {
                trimmed.to_owned()
            }
        };
        let mut layer = XyzOverlayLayer {
            id,
            profile_name,
            name,
            url_template: sanitized_url,
            tms_flip_y: open.tms_flip_y,
            max_level: open.max_level.clamp(
                *CUSTOM_MAX_LEVEL_RANGE.start(),
                *CUSTOM_MAX_LEVEL_RANGE.end(),
            ),
            attribution: open.attribution.trim().to_owned(),
            visible: open.visible,
            opacity: clamp_opacity(open.opacity),
            pending_spec: None,
            active_spec: None,
            config_error: None,
            observed_tile_bytes: 0,
        };
        match layer.build_spec(xyz_settings) {
            Ok(spec) => {
                layer.pending_spec = Some(spec.clone());
                if self.live_pipeline.is_some() {
                    layer.active_spec = Some(spec);
                }
            }
            Err(err) => {
                layer.config_error = Some(err.to_string());
            }
        }
        self.xyz_overlays.push(layer);
        self.sync_pipeline_specs();
        id
    }

    /// Apply a UI edit to a Pass-2 transparent XYZ overlay, returning explicit
    /// eviction intent when an overlay source is removed.
    pub(crate) fn edit_xyz_overlay(
        &mut self,
        id: XyzOverlayId,
        edit: XyzOverlayEdit,
    ) -> XyzOverlayMutation {
        let Some(idx) = self.xyz_overlays.iter().position(|ov| ov.id == id) else {
            return XyzOverlayMutation::default();
        };
        match edit {
            XyzOverlayEdit::SetVisible(visible) => {
                if self.xyz_overlays[idx].visible == visible {
                    return XyzOverlayMutation::default();
                }
                self.xyz_overlays[idx].visible = visible;
                self.sync_pipeline_specs();
                XyzOverlayMutation {
                    changed: true,
                    evict_pass2_source: None,
                }
            }
            XyzOverlayEdit::SetOpacity(opacity) => {
                let clamped = clamp_opacity(opacity);
                if (self.xyz_overlays[idx].opacity - clamped).abs() <= f32::EPSILON {
                    return XyzOverlayMutation::default();
                }
                self.xyz_overlays[idx].opacity = clamped;
                XyzOverlayMutation {
                    changed: true,
                    evict_pass2_source: None,
                }
            }
            XyzOverlayEdit::MoveUp => {
                if idx + 1 >= self.xyz_overlays.len() {
                    return XyzOverlayMutation::default();
                }
                self.xyz_overlays.swap(idx, idx + 1);
                XyzOverlayMutation {
                    changed: true,
                    evict_pass2_source: None,
                }
            }
            XyzOverlayEdit::MoveDown => {
                if idx == 0 {
                    return XyzOverlayMutation::default();
                }
                self.xyz_overlays.swap(idx - 1, idx);
                XyzOverlayMutation {
                    changed: true,
                    evict_pass2_source: None,
                }
            }
            XyzOverlayEdit::Remove => {
                let removed = self.xyz_overlays.remove(idx);
                let removed_src = removed
                    .active_spec
                    .as_ref()
                    .or(removed.pending_spec.as_ref())
                    .map(LiveBasemapSpec::source_id);
                let still_used = removed_src.is_some_and(|src| {
                    self.xyz_overlays.iter().any(|ov| {
                        ov.active_spec
                            .as_ref()
                            .or(ov.pending_spec.as_ref())
                            .is_some_and(|s| s.source_id() == src)
                    })
                });
                self.sync_pipeline_specs();
                XyzOverlayMutation {
                    changed: true,
                    evict_pass2_source: if still_used { None } else { removed_src },
                }
            }
            XyzOverlayEdit::Retry => {
                if let (Some(pipeline), Some(spec)) =
                    (&self.live_pipeline, &self.xyz_overlays[idx].active_spec)
                {
                    pipeline.retry_failed_source(spec.source_id());
                }
                XyzOverlayMutation {
                    changed: true,
                    evict_pass2_source: None,
                }
            }
        }
    }

    /// Clear all Pass-2 transparent XYZ overlays and return their distinct
    /// [`SourceId`]s for Pass-2 GPU/upload cache eviction.
    pub(crate) fn clear_xyz_overlays(&mut self) -> Vec<SourceId> {
        let mut removed = Vec::new();
        for ov in self.xyz_overlays.drain(..) {
            if let Some(src) = ov
                .active_spec
                .as_ref()
                .or(ov.pending_spec.as_ref())
                .map(LiveBasemapSpec::source_id)
                && !removed.contains(&src)
            {
                removed.push(src);
            }
        }
        self.sync_pipeline_specs();
        removed
    }

    pub(super) fn refresh_xyz_overlay_specs(
        &mut self,
        xyz_settings: &XyzSettings,
    ) -> (bool, Vec<SourceId>) {
        let mut changed = false;
        let mut old_sources = Vec::new();
        for ov in &mut self.xyz_overlays {
            let prev_active = ov.active_spec.clone();
            let prev_src = prev_active.as_ref().map(LiveBasemapSpec::source_id);
            match ov.build_spec(xyz_settings) {
                Ok(spec) => {
                    ov.config_error = None;
                    ov.pending_spec = Some(spec.clone());
                    if self.live_pipeline.is_some() {
                        ov.active_spec = Some(spec);
                    } else {
                        ov.active_spec = None;
                    }
                }
                Err(err) => {
                    ov.config_error = Some(err.to_string());
                    ov.pending_spec = None;
                    ov.active_spec = None;
                }
            }
            if prev_active != ov.active_spec {
                changed = true;
                if let Some(src) = prev_src
                    && ov.active_spec.as_ref().map(LiveBasemapSpec::source_id) != Some(src)
                {
                    old_sources.push(src);
                }
            }
        }
        old_sources.retain(|src| {
            !self
                .xyz_overlays
                .iter()
                .any(|ov| ov.active_spec.as_ref().map(LiveBasemapSpec::source_id) == Some(*src))
        });
        (changed, old_sources)
    }
}
