//! Authenticated, refresh-capable open request builders (`RemoteCogRequest`,
//! `RemoteBandMathRequest`, `TimelineOpenRequest`) for [`StacSession`].

use veldmap_core::domain::QaMaskSchema;
use veldmap_core::tile::BandKey;

use crate::layers::{
    BandMathAssetOpenSpec, LayerStyleSpec, RemoteBandMathRequest, RemoteCogRequest,
    RemoteCogSourceSpec, StacCogAuthMode, TimelineOpenRequest,
};
use crate::storage::settings::StacSettings;

use super::auth::{
    AuthTrust, SearchAuthContext, build_stac_item_refresh_policy, effective_persisted_auth_mode,
    resolve_cog_auth,
};
use super::session::StacSession;
use super::timeline::{StacTimelineMode, build_stac_timeline_request};
use super::{StacCogStreamSpec, StacRecipeAssetView};

/// Translate a UI [`StacRecipeAssetView`] into a [`BandMathAssetOpenSpec::Remote`]
/// with resolved credentials and origin-fenced `401`/`403` item-refresh policy.
pub(super) fn to_remote_band_spec(
    asset: &StacRecipeAssetView,
    auth_mode: StacCogAuthMode,
    stac_settings: &StacSettings,
    resolve_auth: &impl Fn(&str, StacCogAuthMode) -> (String, Vec<(String, String)>),
) -> BandMathAssetOpenSpec {
    let (url, extra_headers) = resolve_auth(asset.href.as_str(), auth_mode);
    let refresh_policy = build_stac_item_refresh_policy(
        asset.stac_item_href.as_deref(),
        asset.asset_key.as_deref(),
        AuthTrust::LocalSession,
        stac_settings,
    );
    BandMathAssetOpenSpec::Remote {
        label: asset.label.clone(),
        remote: RemoteCogSourceSpec {
            url,
            auth_mode,
            extra_headers,
            external_bands: asset.external_bands.clone(),
            stac_item_href: asset.stac_item_href.clone(),
            asset_key: asset.asset_key.clone(),
            refresh_policy,
        },
        band: BandKey::Index(0),
    }
}

impl StacSession {
    /// Resolve origin-aware URL & custom HTTP headers for opening a remote COG
    /// using this session's last search-result auth context and `stac_settings`.
    pub(super) fn resolve_cog_auth(
        &self,
        url: &str,
        mode: StacCogAuthMode,
        stac_settings: &StacSettings,
    ) -> (String, Vec<(String, String)>) {
        let (uses_custom_auth, catalog_endpoint, result_auth) = self.search_auth_context();
        resolve_cog_auth(
            url,
            mode,
            SearchAuthContext {
                uses_custom_auth,
                catalog_endpoint,
                result_auth,
            },
            stac_settings,
        )
    }

    /// Normalize `mode` against this session's active search-result auth flag
    /// for safe persistence in `session.json` / `.veldmap.json`.
    fn effective_persisted_auth_mode(&self, mode: StacCogAuthMode) -> StacCogAuthMode {
        effective_persisted_auth_mode(mode, self.uses_custom_auth())
    }

    /// Build an authenticated, refresh-capable [`RemoteCogRequest`] from a UI
    /// [`StacCogStreamSpec`].
    pub(crate) fn build_cog_request(
        &self,
        spec: StacCogStreamSpec,
        stac_settings: &StacSettings,
    ) -> RemoteCogRequest {
        let raw_url = spec.url.into_inner();
        let persisted_auth = self.effective_persisted_auth_mode(spec.auth_mode);
        let (url, extra_headers) = self.resolve_cog_auth(&raw_url, spec.auth_mode, stac_settings);
        let refresh_policy = build_stac_item_refresh_policy(
            spec.stac_item_href.as_deref(),
            spec.asset_key.as_deref(),
            AuthTrust::LocalSession,
            stac_settings,
        );
        RemoteCogRequest {
            remote: RemoteCogSourceSpec {
                url,
                auth_mode: persisted_auth,
                extra_headers,
                external_bands: spec.external_bands,
                stac_item_href: spec.stac_item_href,
                asset_key: spec.asset_key,
                refresh_policy,
            },
            title: spec.title,
            visible: true,
            opacity: 1.0,
            style: spec.is_scl.then(LayerStyleSpec::sentinel2_scl),
            local_lens: None,
            fly_to: true,
            restore_id: None,
        }
    }
}

/// Parameters for opening a 1-click STAC Scene Recipe or built-in sample recipe.
pub(crate) struct StacRecipeStreamSpec {
    pub(crate) title: String,
    pub(crate) recipe_id: String,
    pub(crate) qa_schema: Option<QaMaskSchema>,
    pub(crate) auth_mode: StacCogAuthMode,
    pub(crate) bands: Vec<StacRecipeAssetView>,
    pub(crate) qa: Option<StacRecipeAssetView>,
}

impl StacSession {
    /// Build an authenticated, refresh-capable [`RemoteBandMathRequest`] for a
    /// 1-click STAC Scene Recipe or built-in sample recipe.
    pub(crate) fn build_recipe_request(
        &self,
        spec: StacRecipeStreamSpec,
        stac_settings: &StacSettings,
    ) -> RemoteBandMathRequest {
        let persisted_auth = self.effective_persisted_auth_mode(spec.auth_mode);
        let resolve = |url: &str, m: StacCogAuthMode| self.resolve_cog_auth(url, m, stac_settings);
        let resolved_bands = spec
            .bands
            .iter()
            .map(|b| to_remote_band_spec(b, persisted_auth, stac_settings, &resolve))
            .collect();
        let resolved_qa = spec
            .qa
            .as_ref()
            .map(|q| to_remote_band_spec(q, persisted_auth, stac_settings, &resolve));
        RemoteBandMathRequest {
            title: spec.title,
            recipe_id: Some(spec.recipe_id),
            qa_schema: spec.qa_schema,
            bands: resolved_bands,
            qa: resolved_qa,
            visible: true,
            opacity: 1.0,
            style: None,
            fly_to: true,
            restore_id: None,
        }
    }

    /// Build a chronologically ordered [`TimelineOpenRequest`] from currently
    /// loaded STAC search results matching `group_key` (`mgrs_tile` or `"AOI"`).
    pub(crate) fn build_timeline_request(
        &self,
        group_key: &str,
        mode: StacTimelineMode,
        stac_settings: &StacSettings,
    ) -> Result<TimelineOpenRequest, String> {
        let auth_mode = self.effective_persisted_auth_mode(StacCogAuthMode::FromSearchResult);
        let (items, item_views) = self.active_items_and_views();
        build_stac_timeline_request(
            items,
            item_views,
            group_key,
            mode,
            auth_mode,
            stac_settings,
            |url, m| self.resolve_cog_auth(url, m, stac_settings),
        )
    }
}
