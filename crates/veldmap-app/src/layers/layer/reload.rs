//! Cache-bypassing local reload lifecycle state and transitions for
//! [`OverlayLayer`].

use std::path::PathBuf;
use std::sync::Arc;

use veldmap_core::geo::Frame;
use veldmap_core::sync::CancelToken;
use veldmap_core::tile::SourceId;
use veldmap_raster::RasterSource;

use super::super::LayerInitOptions;
use super::{LayerKind, OverlayLayer};

/// Layer-domain state transition record returned by [`OverlayLayer::begin_reload`].
pub(in crate::layers) struct ReloadPrep {
    pub(in crate::layers) reload_seq: u64,
    pub(in crate::layers) old_source: SourceId,
    pub(in crate::layers) old_cancel: Option<CancelToken>,
}

/// Cohesive per-layer reload lifecycle state.
#[derive(Default)]
pub(super) struct ReloadState {
    in_progress: bool,
    seq: u64,
    cancel: Option<CancelToken>,
}

impl ReloadState {
    const fn is_in_progress(&self) -> bool {
        self.in_progress
    }

    const fn seq(&self) -> u64 {
        self.seq
    }

    const fn matches_seq(&self, seq: u64) -> bool {
        self.seq == seq
    }

    fn begin(&mut self, cancel: CancelToken) -> (u64, Option<CancelToken>) {
        let old_cancel = self.cancel.replace(cancel);
        self.seq = self.seq.saturating_add(1);
        self.in_progress = true;
        (self.seq, old_cancel)
    }

    fn clear_active(&mut self) {
        self.in_progress = false;
        self.cancel = None;
    }

    fn take_cancel(&mut self) -> Option<CancelToken> {
        self.cancel.take()
    }
}

impl OverlayLayer {
    pub(in crate::layers) fn is_active(&self) -> bool {
        self.visible && !self.reload.is_in_progress()
    }

    pub(in crate::layers) fn is_reloading(&self) -> bool {
        self.reload.is_in_progress()
    }

    pub(in crate::layers) fn begin_reload(&mut self, cancel: CancelToken) -> Option<ReloadPrep> {
        let old_source = self.single_asset()?.source_id();
        let (reload_seq, old_cancel) = self.reload.begin(cancel);
        self.clear_wanted();
        Some(ReloadPrep {
            reload_seq,
            old_source,
            old_cancel,
        })
    }

    pub(in crate::layers) fn abort_reload(&mut self) {
        self.reload.clear_active();
    }

    pub(in crate::layers) fn matches_reload_seq(&self, seq: u64) -> bool {
        self.reload.matches_seq(seq)
    }

    pub(in crate::layers) fn fail_reload(&mut self, error: String) {
        self.reload.clear_active();
        self.last_error = Some(error);
    }

    pub(in crate::layers) fn replace_reloaded(
        &mut self,
        path: PathBuf,
        source: Arc<dyn RasterSource>,
        frame: Frame,
        relaid: u64,
    ) -> Option<SourceId> {
        let asset = self.single_asset()?;
        let old_src = asset.source_id();
        let old_override = asset.geo().crs_override().cloned();
        let old_epoch = asset.geo().crs_override_epoch();
        let saved_style = self.saved_style();
        let saved_local_lens = self.saved_local_lens();
        let old_role_overrides = match &self.kind {
            LayerKind::SingleRaster { role_overrides, .. } => role_overrides.clone(),
            _ => Vec::new(),
        };
        let mut replacement = Self::from_source(
            self.id,
            path,
            source,
            frame,
            LayerInitOptions {
                crs_override: old_override,
                visible: self.visible,
                opacity: self.opacity,
                style: saved_style,
                local_lens: saved_local_lens.map(Box::new),
            },
            relaid,
        );
        replacement.pin_root = self.pin_root;
        replacement.reload.seq = self.reload.seq();
        if let LayerKind::SingleRaster {
            asset,
            role_overrides,
            ..
        } = &mut replacement.kind
        {
            asset.geo_mut().set_crs_override_epoch(old_epoch);
            if role_overrides.is_empty() && !old_role_overrides.is_empty() {
                *role_overrides = super::super::local_lens::sanitize_role_overrides(
                    asset.source().description(),
                    &old_role_overrides,
                );
            }
        }
        *self = replacement;
        Some(old_src)
    }

    pub(in crate::layers) fn take_reload_cancel(&mut self) -> Option<CancelToken> {
        self.reload.take_cancel()
    }
}
