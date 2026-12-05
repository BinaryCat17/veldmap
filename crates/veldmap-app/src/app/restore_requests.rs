//! Pure translation from a persisted [`SavedLayerEntry`] into a unified
//! [`LayerOpenSpec`] dispatched through [`crate::scene::SceneState::open_layer`].

use crate::layers::{
    BandMathAssetOpenSpec, CatalogMosaicOpenRequest, DemMosaicOpenRequest, RemoteBandMathRequest,
    RemoteCogRequest, RemoteCogSourceSpec, TimelineEpochSourceSpec, TimelineEpochSpec,
    TimelineOpenRequest,
};
use crate::scene::LayerOpenSpec;
use crate::stac::{AuthTrust, build_stac_item_refresh_policy, resolve_persisted_cog_auth};
use crate::storage::session::{
    SavedBandAssetSource, SavedLayerEntry, SavedRemoteAssetRef, SavedTimelineEpochSource,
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
        SavedBandAssetSource::Local { label, path, .. } => BandMathAssetOpenSpec::Local {
            label: label.clone(),
            path: path.clone(),
            crs_override: src.local_crs_override(),
            band: src.band_key(),
        },
        SavedBandAssetSource::Remote { label, remote, .. } => BandMathAssetOpenSpec::Remote {
            label: label.clone(),
            remote: resolve_remote_source_spec(remote, trust, stac_settings),
            band: src.band_key(),
        },
        SavedBandAssetSource::DemMosaic { label, preset } => {
            let p = preset.unwrap_or_default();
            BandMathAssetOpenSpec::DemMosaic {
                label: label.clone(),
                preset: p,
                base_url: p.default_base_url().to_owned(),
            }
        }
    }
}

/// Convert any persisted [`SavedLayerEntry`] into a single [`LayerOpenSpec`].
pub(super) fn build_layer_open_spec(
    entry: &SavedLayerEntry,
    restore_id: u64,
    trust: AuthTrust,
    stac_settings: &StacSettings,
) -> LayerOpenSpec {
    match entry {
        SavedLayerEntry::LocalRaster(e) => LayerOpenSpec::LocalRaster {
            path: e.path.clone(),
            fly_to: false,
            visible: e.visible,
            opacity: e.opacity,
            crs_override: e.crs_override.clone(),
            style: e.style.clone(),
            local_lens: e.local_lens.as_deref().cloned(),
            restore_id: Some(restore_id),
        },
        SavedLayerEntry::RemoteCog(e) => LayerOpenSpec::RemoteCog(RemoteCogRequest {
            remote: resolve_remote_source_spec(&e.remote, trust, stac_settings),
            title: e.title.clone(),
            visible: e.visible,
            opacity: e.opacity,
            style: e.style.clone(),
            local_lens: e.local_lens.as_deref().cloned(),
            fly_to: false,
            restore_id: Some(restore_id),
        }),
        SavedLayerEntry::BandMath(e) => {
            let style_spec = e.style.clone();
            let bands = e
                .bands
                .iter()
                .map(|b| build_band_math_asset_spec(b, trust, stac_settings))
                .collect();
            let qa =
                e.qa.as_ref()
                    .map(|q| build_band_math_asset_spec(q, trust, stac_settings));
            LayerOpenSpec::BandMath(RemoteBandMathRequest {
                title: e.title.clone(),
                recipe_id: style_spec.recipe_id.clone(),
                qa_schema: Some(style_spec.qa_schema()),
                bands,
                qa,
                visible: e.visible,
                opacity: e.opacity,
                style: Some(style_spec),
                fly_to: false,
                restore_id: Some(restore_id),
            })
        }
        SavedLayerEntry::Timeline(e) => {
            let bm_style = e.band_math_style.clone();
            let qa_schema = bm_style
                .as_ref()
                .map(crate::layers::BandMathStyleSpec::qa_schema);
            let epochs = e
                .epochs
                .iter()
                .map(|ep| {
                    let source = match &ep.source {
                        SavedTimelineEpochSource::LocalSingle { path, .. } => {
                            TimelineEpochSourceSpec::LocalSingle {
                                path: path.clone(),
                                crs_override: ep.source.local_crs_override(),
                            }
                        }
                        SavedTimelineEpochSource::RemoteSingle { remote } => {
                            TimelineEpochSourceSpec::RemoteSingle {
                                remote: resolve_remote_source_spec(remote, trust, stac_settings),
                            }
                        }
                        SavedTimelineEpochSource::BandMath { bands, qa } => {
                            TimelineEpochSourceSpec::BandMath {
                                bands: bands
                                    .iter()
                                    .map(|b| build_band_math_asset_spec(b, trust, stac_settings))
                                    .collect(),
                                qa: qa
                                    .as_ref()
                                    .map(|q| build_band_math_asset_spec(q, trust, stac_settings)),
                            }
                        }
                    };
                    TimelineEpochSpec {
                        label: ep.label.clone(),
                        date_label: ep.date_label.clone(),
                        sort_key: ep.sort_key.clone(),
                        cloud_cover: ep.cloud_cover,
                        source,
                    }
                })
                .collect();
            LayerOpenSpec::Timeline(TimelineOpenRequest {
                title: e.title.clone(),
                epochs,
                recipe_id: e.recipe_id.clone(),
                qa_schema,
                band_math_style: bm_style,
                single_style: e.single_style.clone(),
                visible: e.visible,
                opacity: e.opacity,
                active_idx: Some(e.active_idx),
                compare: Some(e.compare),
                max_cloud_cover: e.max_cloud_cover,
                diff_colormap: Some(e.diff.colormap()),
                diff_invert_colormap: e.diff.diff_invert_colormap,
                diff_stretch_min: Some(e.diff.diff_stretch_min),
                diff_stretch_max: Some(e.diff.diff_stretch_max),
                fly_to: false,
            })
        }
        SavedLayerEntry::DemMosaic(e) => LayerOpenSpec::DemMosaic(DemMosaicOpenRequest {
            preset: e.preset(),
            custom_base_url: e.custom_base_url.clone(),
            title: Some(e.title.clone()),
            visible: e.visible,
            opacity: e.opacity,
            relief: Some(e.relief.clone()),
            terrain_drape: e.terrain_drape,
        }),
        SavedLayerEntry::CatalogMosaic(e) => {
            let style = e.style.clone();
            let qa_mask_enabled = style
                .as_ref()
                .is_none_or(crate::layers::BandMathStyleSpec::resolved_qa_mask_enabled);
            LayerOpenSpec::CatalogMosaic(CatalogMosaicOpenRequest {
                title: e.title.clone(),
                sensor_profile_id: e.sensor_profile_id.clone(),
                lens: e.lens(),
                visible: e.visible,
                opacity: e.opacity,
                max_cloud_cover: e.max_cloud_cover,
                qa_mask_enabled,
                qa_snow_user_overridden: e.qa_snow_user_overridden,
                compare: e.compare(),
                style,
                diff_style: e.diff_style(),
            })
        }
    }
}
