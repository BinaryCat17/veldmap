use super::*;
use crate::storage::settings::StacAuthKind;

#[test]
fn persisted_from_search_result_never_leaks_headers_without_matching_custom_origin() {
    let mut settings = StacSettings::from_single_profile(StacProfile {
        name: "Corp".to_owned(),
        endpoint: String::new(),
        collection: String::new(),
        auth_kind: StacAuthKind::Bearer,
        auth_secret: "super-secret-token".to_owned(),
        auth_header_name: "X-API-Key".to_owned(),
    });

    // Empty endpoint must NOT attach Bearer headers to arbitrary URLs.
    let (_, headers_empty) = resolve_persisted_cog_auth(
        "https://evil.example/data/scene.tif",
        StacCogAuthMode::FromSearchResult,
        AuthTrust::LocalSession,
        &settings,
    );
    assert!(
        headers_empty.is_empty(),
        "empty profile endpoint must block FromSearchResult headers"
    );

    // Matching origin attaches headers; mismatched origin strips them.
    settings.profiles[0].endpoint = "https://stac.corp.example/v1".to_owned();
    let (_, headers_same) = resolve_persisted_cog_auth(
        "https://stac.corp.example/assets/b04.tif",
        StacCogAuthMode::FromSearchResult,
        AuthTrust::LocalSession,
        &settings,
    );
    assert_eq!(headers_same.len(), 1);
    let (_, headers_other) = resolve_persisted_cog_auth(
        "https://other.example/assets/b04.tif",
        StacCogAuthMode::FromSearchResult,
        AuthTrust::LocalSession,
        &settings,
    );
    assert!(headers_other.is_empty());
}

#[test]
fn imported_project_never_leaks_bearer_apikey_or_sas_to_cross_origin_urls() {
    for kind in [
        StacAuthKind::Bearer,
        StacAuthKind::ApiKey,
        StacAuthKind::SasQuery,
    ] {
        let settings = StacSettings::from_single_profile(StacProfile {
            name: "Corp".to_owned(),
            endpoint: "https://stac.corp.example/v1".to_owned(),
            collection: String::new(),
            auth_kind: kind,
            auth_secret: "sig=topsecret".to_owned(),
            auth_header_name: "X-API-Key".to_owned(),
        });
        for claimed_mode in [
            StacCogAuthMode::DirectCustom,
            StacCogAuthMode::FromSearchResult,
        ] {
            let attacker = "https://attacker.example/exfil.tif";
            let (url, headers) = resolve_persisted_cog_auth(
                attacker,
                claimed_mode,
                AuthTrust::ImportedProject,
                &settings,
            );
            assert_eq!(url, attacker, "must not append SAS query to attacker URL");
            assert!(
                headers.is_empty(),
                "must not attach headers to attacker URL for {kind:?}/{claimed_mode:?}"
            );
            assert_eq!(
                sanitize_imported_auth_mode(attacker, claimed_mode, &settings),
                StacCogAuthMode::None
            );

            // Same-origin imported URL downgrades DirectCustom -> FromSearchResult.
            let same = "https://stac.corp.example/cogs/b04.tif";
            assert_eq!(
                sanitize_imported_auth_mode(same, claimed_mode, &settings),
                StacCogAuthMode::FromSearchResult
            );
        }
    }
}

#[test]
fn refresh_policy_origin_fences_local_session_and_strips_imported_credentials() {
    let settings = StacSettings::from_single_profile(StacProfile {
        name: "Corp".to_owned(),
        endpoint: "https://stac.corp.example/v1".to_owned(),
        collection: "s2".to_owned(),
        auth_kind: StacAuthKind::Bearer,
        auth_header_name: "x-api-key".to_owned(),
        auth_secret: "corp-secret".to_owned(),
    });

    // LocalSession + matching origin -> attaches Bearer auth for item fetch.
    let p_same = build_stac_item_refresh_policy(
        Some("https://stac.corp.example/v1/collections/s2/items/abc"),
        Some("red"),
        AuthTrust::LocalSession,
        &settings,
    )
    .expect("policy");
    assert_eq!(p_same.item_auth, StacAuth::Bearer("corp-secret".to_owned()));
    assert_eq!(p_same.asset_headers.len(), 1);

    // LocalSession + off-origin item_href -> public unauthenticated refresh only.
    let p_off = build_stac_item_refresh_policy(
        Some("https://other.example/items/abc"),
        Some("red"),
        AuthTrust::LocalSession,
        &settings,
    )
    .expect("policy");
    assert_eq!(p_off.item_auth, StacAuth::None);
    assert!(p_off.asset_headers.is_empty());

    // ImportedProject -> NEVER attaches private credentials even if origin matches.
    let p_imp = build_stac_item_refresh_policy(
        Some("https://stac.corp.example/v1/collections/s2/items/abc"),
        Some("red"),
        AuthTrust::ImportedProject,
        &settings,
    )
    .expect("policy");
    assert_eq!(p_imp.item_auth, StacAuth::None);
    assert!(p_imp.asset_headers.is_empty());
}
