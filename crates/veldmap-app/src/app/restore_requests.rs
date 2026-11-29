//! Pure translation from persisted `SavedLayerEntry` / `SavedBandAssetSource`
//! / `SavedTimelineEntry` records into live layer-open request structs.

use crate::layers::{
    BandMathAssetOpenSpec, DemMosaicOpenRequest, OpenOverlayRequest, RemoteBandMathRequest,
    RemoteCogRequest, RemoteCogSourceSpec, TimelineCompareMode, TimelineEpochSourceSpec,
    TimelineEpochSpec, TimelineOpenRequest,
};
use crate::stac::{AuthTrust, build_stac_item_refresh_policy, resolve_persisted_cog_auth};
use crate::storage::session::{
    SavedBandAssetSource, SavedBandMathEntry, SavedDemMosaicEntry, SavedLocalRasterEntry,
    SavedRemoteAssetRef, SavedRemoteCogEntry, SavedTimelineEntry, SavedTimelineEpochSource,
};
use crate::storage::settings::StacSettings;

fn resolve_remote_source_spec(
    remote: &SavedRemoteAssetRef,
    trust: AuthTrust,
    stac_settings: &StacSettings,
) -> RemoteCogSourceSpec {
    let auth_mode = remote.auth_mode();
    let (url, extra_headers) =
        resolve_persisted_cog_auth(remote.url(), auth_mode, trust, stac_settings);
    let refresh_policy = build_stac_item_refresh_policy(
        remote.stac_item_href(),
        remote.asset_key(),
        trust,
        stac_settings,
    );
    RemoteCogSourceSpec {
        url,
        auth_mode,
        extra_headers,
        external_bands: remote.external_band_metas(),
        stac_item_href: remote.stac_item_href().map(str::to_owned),
        asset_key: remote.asset_key().map(str::to_owned),
        refresh_policy,
    }
}

fn build_band_math_asset_spec(
    src: &SavedBandAssetSource,
    trust: AuthTrust,
    stac_settings: &StacSettings,
) -> BandMathAssetOpenSpec {
    match src {
        SavedBandAssetSource::Local {
            label,
            path,
            band_index,
            ..
        } => BandMathAssetOpenSpec::Local {
            label: label.clone(),
            path: path.clone(),
            crs_override: src.local_crs_override(),
            band_index: *band_index,
        },
        SavedBandAssetSource::Remote {
            label,
            remote,
            band_index,
        } => BandMathAssetOpenSpec::Remote {
            label: label.clone(),
            remote: resolve_remote_source_spec(remote, trust, stac_settings),
            band_index: *band_index,
        },
    }
}

pub(super) fn build_local_open_request(
    entry: &SavedLocalRasterEntry,
    restore_id: u64,
) -> OpenOverlayRequest<'_> {
    OpenOverlayRequest {
        path: &entry.path,
        fly_to: false,
        visible: entry.visible,
        opacity: entry.opacity,
        crs_override: entry.crs_override(),
        style: entry.style(),
        restore_id: Some(restore_id),
    }
}

pub(super) fn build_remote_cog_request(
    entry: &SavedRemoteCogEntry,
    restore_id: u64,
    trust: AuthTrust,
    stac_settings: &StacSettings,
) -> RemoteCogRequest {
    RemoteCogRequest {
        remote: resolve_remote_source_spec(&entry.remote, trust, stac_settings),
        title: entry.title.clone(),
        is_scl: entry.is_scl,
        visible: entry.visible,
        opacity: entry.opacity,
        style: entry.style(),
        fly_to: false,
        restore_id: Some(restore_id),
    }
}

pub(super) fn build_remote_band_math_request(
    entry: &SavedBandMathEntry,
    restore_id: u64,
    trust: AuthTrust,
    stac_settings: &StacSettings,
) -> RemoteBandMathRequest {
    let style_spec = entry.style();
    let bands = entry
        .bands
        .iter()
        .map(|b| build_band_math_asset_spec(b, trust, stac_settings))
        .collect();
    let scl = entry
        .scl
        .as_ref()
        .map(|s| build_band_math_asset_spec(s, trust, stac_settings));
    RemoteBandMathRequest {
        title: entry.title.clone(),
        preset: style_spec.preset,
        bands,
        scl,
        visible: entry.visible,
        opacity: entry.opacity,
        style: Some(style_spec),
        fly_to: false,
        restore_id: Some(restore_id),
    }
}

pub(super) fn build_timeline_open_request(
    entry: &SavedTimelineEntry,
    trust: AuthTrust,
    stac_settings: &StacSettings,
) -> TimelineOpenRequest {
    let epochs = entry
        .epochs
        .iter()
        .map(|e| {
            let source = match &e.source {
                SavedTimelineEpochSource::LocalSingle { path, .. } => {
                    TimelineEpochSourceSpec::LocalSingle {
                        path: path.clone(),
                        crs_override: e.source.local_crs_override(),
                    }
                }
                SavedTimelineEpochSource::RemoteSingle { remote, is_scl } => {
                    TimelineEpochSourceSpec::RemoteSingle {
                        remote: resolve_remote_source_spec(remote, trust, stac_settings),
                        is_scl: *is_scl,
                    }
                }
                SavedTimelineEpochSource::BandMath { bands, scl } => {
                    TimelineEpochSourceSpec::BandMath {
                        bands: bands
                            .iter()
                            .map(|b| build_band_math_asset_spec(b, trust, stac_settings))
                            .collect(),
                        scl: scl
                            .as_ref()
                            .map(|s| build_band_math_asset_spec(s, trust, stac_settings)),
                    }
                }
            };
            TimelineEpochSpec {
                label: e.label.clone(),
                date_label: e.date_label.clone(),
                sort_key: e.sort_key.clone(),
                cloud_cover: e.cloud_cover,
                source,
            }
        })
        .collect();
    TimelineOpenRequest {
        title: entry.title.clone(),
        epochs,
        recipe_preset: entry.recipe_preset(),
        band_math_style: entry.band_math_style(),
        single_style: entry.single_style(),
        visible: entry.visible,
        opacity: entry.opacity,
        active_idx: Some(entry.active_idx),
        compare: Some(TimelineCompareMode::from(entry.compare)),
        max_cloud_cover: entry.max_cloud_cover,
        diff_colormap: Some(entry.diff_colormap()),
        diff_invert_colormap: entry.diff_invert_colormap,
        diff_stretch_min: Some(entry.diff_stretch_min),
        diff_stretch_max: Some(entry.diff_stretch_max),
        fly_to: false,
    }
}

pub(super) fn build_dem_mosaic_open_request(entry: &SavedDemMosaicEntry) -> DemMosaicOpenRequest {
    DemMosaicOpenRequest {
        preset: entry.preset(),
        custom_base_url: entry.custom_base_url.clone(),
        title: Some(entry.title.clone()),
        visible: entry.visible,
        opacity: entry.opacity,
        relief: Some(entry.relief()),
    }
}
