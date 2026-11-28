use super::super::types::StacAuth;
use super::*;

#[test]
fn append_search_path_and_sas_preserve_query_and_fragment() {
    assert_eq!(
        append_search_path("https://example.org/stac/v1/?api=1#top"),
        "https://example.org/stac/v1/search?api=1#top"
    );
    assert_eq!(
        append_search_path("https://example.org/stac/v1/search?api=1"),
        "https://example.org/stac/v1/search?api=1"
    );

    let sas = StacAuth::SasQuery("?sv=2024&sig=abc".to_owned());
    assert_eq!(
        sas.apply_to_url("https://blob.example/a.tif#band1"),
        "https://blob.example/a.tif?sv=2024&sig=abc#band1"
    );
    assert_eq!(
        sas.apply_to_url("https://blob.example/a.tif?x=1#band1"),
        "https://blob.example/a.tif?x=1&sv=2024&sig=abc#band1"
    );
}

#[test]
fn prepare_search_request_redacts_short_custom_api_key_and_sas_and_bearer() {
    let query = StacSearchQuery {
        bbox: Some([0.0, 0.0, 1.0, 1.0]),
        intersects: None,
        datetime: None,
        max_cloud_cover: None,
        sort_by: None,
        limit: 10,
    };

    let api_key_cfg = StacCatalogConfig {
        endpoint: "https://stac.example.org/v1".to_owned(),
        collection: "sentinel-2-l2a".to_owned(),
        auth: StacAuth::ApiKey {
            header_name: "X-Custom-Pass".to_owned(),
            value: "s3cr!".to_owned(),
        },
    };
    let (prepared_key, _) = prepare_search_request(&api_key_cfg, &query).expect("api key");
    assert!(prepared_key.secrets.iter().any(|s| s.raw() == "s3cr!"));

    let sas_cfg = StacCatalogConfig {
        auth: StacAuth::SasQuery("?sv=2024&sig=tok".to_owned()),
        ..api_key_cfg.clone()
    };
    let (prepared_sas, _) = prepare_search_request(&sas_cfg, &query).expect("sas");
    assert!(
        prepared_sas
            .secrets
            .iter()
            .any(|s| s.raw() == "sv=2024&sig=tok")
    );

    let bearer_cfg = StacCatalogConfig {
        auth: StacAuth::Bearer("abc".to_owned()),
        ..api_key_cfg
    };
    let (prepared_bearer, _) = prepare_search_request(&bearer_cfg, &query).expect("bearer");
    assert!(prepared_bearer.secrets.iter().any(|s| s.raw() == "abc"));
}

#[test]
fn whitespace_only_auth_does_not_block_off_origin_next_links() {
    let query = StacSearchQuery::default();
    let off_origin_next = StacNextLink {
        href: "https://cdn.other.example/v1/search?page=2".to_owned(),
        method: StacNextMethod::Get,
        body: None,
        merge: false,
    };

    let empty_auths = [
        StacAuth::None,
        StacAuth::Bearer("   \t\n  ".to_owned()),
        StacAuth::ApiKey {
            header_name: "   ".to_owned(),
            value: "secret".to_owned(),
        },
        StacAuth::ApiKey {
            header_name: "x-api-key".to_owned(),
            value: " \t ".to_owned(),
        },
        StacAuth::SasQuery("  ??&&  ".to_owned()),
    ];

    for auth in empty_auths {
        assert!(
            !auth.has_credentials(),
            "expected empty/whitespace auth to report no credentials: {auth:?}"
        );
        let catalog = StacCatalogConfig {
            endpoint: "https://stac.example.org/v1".to_owned(),
            collection: "sentinel-2-l2a".to_owned(),
            auth,
        };
        let (prepared, method, body) = prepare_next_request(&catalog, &query, &off_origin_next)
            .expect("whitespace-only auth must not trigger off-origin next-link rejection");
        assert_eq!(method, Method::GET);
        assert!(body.is_none());
        assert!(!prepared.uses_auth);
        assert!(prepared.custom_headers.is_empty());
    }

    let active_auths = [
        StacAuth::Bearer("tok".to_owned()),
        StacAuth::ApiKey {
            header_name: "x-api-key".to_owned(),
            value: "tok".to_owned(),
        },
        StacAuth::SasQuery("?sig=abc".to_owned()),
    ];

    for auth in active_auths {
        assert!(
            auth.has_credentials(),
            "expected active auth to report credentials: {auth:?}"
        );
        let catalog = StacCatalogConfig {
            endpoint: "https://stac.example.org/v1".to_owned(),
            collection: "sentinel-2-l2a".to_owned(),
            auth,
        };
        let err = prepare_next_request(&catalog, &query, &off_origin_next)
            .err()
            .expect("active auth must still reject off-origin next link");
        assert!(matches!(err, StacError::LinkRejected(_)));
    }
}
