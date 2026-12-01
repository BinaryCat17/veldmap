use super::TileValidationError;
use crate::redact::sanitize_url_for_display;
use crate::{
    CustomBasemapConfig, LiveBasemapSpec, NetError, is_valid_gibs_date, same_xyz_template_origin,
    sanitize_xyz_url_template_for_persistence,
};
use veldmap_core::tile::{GlobeScheme, PlanetaryScheme, QuadTileId};

#[test]
fn gibs_and_eox_specs_enforce_polar_cap_and_max_level_contracts() {
    let gibs = LiveBasemapSpec::nasa_gibs_viirs("2024-07-01").expect("valid date");
    assert_eq!(gibs.scheme(), GlobeScheme::WebMercator);
    assert_eq!(gibs.max_level(), 9);
    let url = gibs
        .resolve_url(QuadTileId {
            scheme: PlanetaryScheme::WebMercator,
            level: 3,
            x: 5,
            y: 2,
        })
        .expect("valid gibs tile");
    assert!(url.contains("/2024-07-01/GoogleMapsCompatible_Level9/3/2/5.jpg"));

    assert!(matches!(
        gibs.resolve_url(QuadTileId {
            scheme: PlanetaryScheme::PolarCap { north: true },
            level: 0,
            x: 0,
            y: 0,
        }),
        Err(TileValidationError::PolarCapForbidden)
    ));

    assert!(matches!(
        gibs.resolve_url(QuadTileId {
            scheme: PlanetaryScheme::Geodetic,
            level: 0,
            x: 0,
            y: 0,
        }),
        Err(TileValidationError::SchemeMismatch { .. })
    ));
    assert!(matches!(
        gibs.resolve_url(QuadTileId {
            scheme: PlanetaryScheme::WebMercator,
            level: 1,
            x: 2,
            y: 0,
        }),
        Err(TileValidationError::TileOutOfRange { .. })
    ));

    assert!(matches!(
        gibs.resolve_url(QuadTileId {
            scheme: PlanetaryScheme::WebMercator,
            level: 10,
            x: 0,
            y: 0,
        }),
        Err(TileValidationError::LevelAboveMax {
            level: 10,
            max_level: 9
        })
    ));

    let eox = LiveBasemapSpec::eox_sentinel2_cloudless();
    assert_eq!(eox.max_level(), 14);
    assert!(
        eox.attribution()
            .contains("Sentinel-2 cloudless - https://s2maps.eu by EOX IT Services GmbH")
    );
    assert!(
        eox.attribution()
            .contains("Contains modified Copernicus Sentinel data 2023 & 2024")
    );
    assert!(eox.attribution().contains("CC BY-NC-SA 4.0"));
    assert!(eox.attribution().contains("Non-Commercial"));
    assert!(!eox.attribution().contains("CC BY 4.0"));
    assert!(
        eox.resolve_url(QuadTileId {
            scheme: PlanetaryScheme::WebMercator,
            level: 14,
            x: 0,
            y: 0,
        })
        .is_ok()
    );
    assert!(matches!(
        eox.resolve_url(QuadTileId {
            scheme: PlanetaryScheme::WebMercator,
            level: 15,
            x: 0,
            y: 0,
        }),
        Err(TileValidationError::LevelAboveMax { .. })
    ));
}

#[test]
fn custom_xyz_tms_handles_subdomains_flip_y_ipv6_encoding_and_redaction() {
    let base_cfg = CustomBasemapConfig {
        name: "Custom",
        url_template: "https://alice:pw@{s}.tiles.example.org/{z}/{x}/{y}.png?token={key}&inline=secret42",
        api_key: "sec+ret/key 99",
        tms_flip_y: true,
        max_level: 6,
        attribution: "Example",
    };
    let spec = LiveBasemapSpec::custom(base_cfg.clone()).expect("build custom");
    let url = spec
        .resolve_url(QuadTileId {
            scheme: PlanetaryScheme::WebMercator,
            level: 2,
            x: 1,
            y: 0,
        })
        .expect("resolve custom url");
    assert_eq!(
        url,
        "https://alice:pw@b.tiles.example.org/2/1/3.png?token=sec%2Bret%2Fkey%2099&inline=secret42"
    );

    // Debug output and redact_secrets must redact API keys, inline query tokens,
    // AND user:pass@ authority credentials.
    let dbg = format!("{spec:?}");
    assert!(!dbg.contains("sec+ret"));
    assert!(!dbg.contains("alice:pw"));
    assert!(!dbg.contains("secret42"), "query string must be redacted");
    assert!(!spec.cache_key().contains("sec"));
    assert_eq!(
        spec.redact_secrets(&url),
        "https://<redacted>@b.tiles.example.org/2/1/3.png?<redacted>"
    );
    assert_eq!(
        spec.redact_secrets("err: sec%2bret%2fkey%2099"),
        "err: <redacted>"
    );
    assert_eq!(
        sanitize_url_for_display("http://user:pw@[::1]:8080/{z}/{x}/{y}.png?tok=abc"),
        "http://<redacted>@[::1]:8080/{z}/{x}/{y}.png?<redacted>"
    );

    let higher_max = LiveBasemapSpec::custom(CustomBasemapConfig {
        max_level: 14,
        ..base_cfg.clone()
    })
    .expect("build higher max");
    assert_eq!(spec.cache_key(), higher_max.cache_key());
    assert_eq!(spec.source_id(), higher_max.source_id());

    // Bracketed IPv6 literal templates are accepted cleanly.
    let ipv6 = LiveBasemapSpec::custom(CustomBasemapConfig {
        url_template: "http://[::1]:8080/{z}/{x}/{y}.png",
        tms_flip_y: false,
        api_key: "",
        ..base_cfg.clone()
    })
    .expect("ipv6 template");
    assert_eq!(
        ipv6.resolve_url(QuadTileId {
            scheme: PlanetaryScheme::WebMercator,
            level: 1,
            x: 0,
            y: 1,
        })
        .expect("ipv6 url"),
        "http://[::1]:8080/1/0/1.png"
    );

    let neg_y = LiveBasemapSpec::custom(CustomBasemapConfig {
        url_template: "https://tiles.example.org/{z}/{x}/{-y}.png",
        tms_flip_y: false,
        api_key: "",
        ..base_cfg.clone()
    })
    .expect("neg y");
    assert_eq!(
        neg_y
            .resolve_url(QuadTileId {
                scheme: PlanetaryScheme::WebMercator,
                level: 2,
                x: 1,
                y: 0,
            })
            .expect("neg y url"),
        "https://tiles.example.org/2/1/3.png"
    );

    // Single-pass scanner edge cases: nested braces `{{z}}`, unknown `{style}`,
    // empty/non-empty `{api_key}`/`{key}`, and trailing unclosed `{`.
    let edge_empty = LiveBasemapSpec::custom(CustomBasemapConfig {
        url_template: "https://tiles.example.org/{{z}}/{style}/{z}{x}{y}.png?a={api_key}&b={key}&c={",
        tms_flip_y: false,
        api_key: "",
        ..base_cfg.clone()
    })
    .expect("edge empty");
    let tile = QuadTileId {
        scheme: PlanetaryScheme::WebMercator,
        level: 3,
        x: 4,
        y: 5,
    };
    assert_eq!(
        edge_empty.resolve_url(tile).expect("edge empty url"),
        "https://tiles.example.org/{3}/{style}/345.png?a=&b=&c={"
    );
    let edge_key = LiveBasemapSpec::custom(CustomBasemapConfig {
        url_template: "https://tiles.example.org/{{z}}/{z}/{x}/{y}.png?a={api_key}&b={key}",
        tms_flip_y: false,
        api_key: "k+1",
        ..base_cfg.clone()
    })
    .expect("edge key");
    assert_eq!(
        edge_key.resolve_url(tile).expect("edge key url"),
        "https://tiles.example.org/{3}/3/4/5.png?a=k%2B1&b=k%2B1"
    );

    for bad in [
        "ftp://example.com/{z}/{x}/{y}.png",
        "https://{z}/{x}/{y}.png",
        "https://{-y}/{z}/{x}/{y}.png",
        "https://example.com/{z}/{x}/{y}.png bad",
    ] {
        assert!(
            matches!(
                LiveBasemapSpec::custom(CustomBasemapConfig {
                    url_template: bad,
                    ..base_cfg.clone()
                }),
                Err(NetError::InvalidUrlTemplate(_))
            ),
            "expected InvalidUrlTemplate for {bad:?}"
        );
    }
}

#[test]
fn iso_date_validation_accepts_valid_and_rejects_malformed() {
    assert!(is_valid_gibs_date("2024-07-01"));
    assert!(is_valid_gibs_date("2024-02-29"));
    assert!(!is_valid_gibs_date("2023-02-29"));
    assert!(!is_valid_gibs_date("2024-02-31"));
    assert!(!is_valid_gibs_date("2024-13-01"));
    assert!(!is_valid_gibs_date("not-a-date"));
    assert!(!is_valid_gibs_date("1999-12-31"));
    assert!(is_valid_gibs_date("2000-01-01"));
    assert!(is_valid_gibs_date("2100-12-31"));
    assert!(!is_valid_gibs_date("2101-01-01"));
    assert!(!is_valid_gibs_date(" 2024-07-01"));
    assert!(!is_valid_gibs_date("2024-07-01 "));
    assert!(!is_valid_gibs_date("2024-07-01T00:00:00Z"));
    assert!(matches!(
        LiveBasemapSpec::nasa_gibs_viirs("bad-date"),
        Err(NetError::InvalidDate(_))
    ));
}

#[test]
fn xyz_template_sanitization_preserves_placeholders_and_benign_params_and_strips_secrets() {
    // Preserves {s}/{z}/{x}/{y}/{key}/{api_key} and benign query params while
    // stripping user:pass@, #fragment, and literal secret query params.
    assert_eq!(
        sanitize_xyz_url_template_for_persistence(
            "  HTTPS://alice:pw@tiles.example.com/{z}/{x}/{y}.webp?layers=cadastral&key={key}&token=literal_secret&style=light#frag  "
        )
        .as_deref(),
        Some("https://tiles.example.com/{z}/{x}/{y}.webp?layers=cadastral&key={key}&style=light")
    );
    assert_eq!(
        sanitize_xyz_url_template_for_persistence(
            "https://{s}.tiles.example.com/{z}/{x}/{-y}.png?api_key={api_key}&access_token=topsecret"
        )
        .as_deref(),
        Some("https://{s}.tiles.example.com/{z}/{x}/{-y}.png?api_key={api_key}")
    );
    assert_eq!(
        sanitize_xyz_url_template_for_persistence(
            "https://tiles.example.com/{z}/{x}/{y}.png?key=hardcoded_key_123"
        )
        .as_deref(),
        Some("https://tiles.example.com/{z}/{x}/{y}.png")
    );
    assert!(sanitize_xyz_url_template_for_persistence("ftp://host/{z}/{x}/{y}.png").is_none());
    assert!(
        sanitize_xyz_url_template_for_persistence("https://host/no-placeholders.png").is_none()
    );

    // Origin matching across exact hosts, default ports, and {s} subdomains.
    assert!(same_xyz_template_origin(
        "https://tiles.example.com:443/{z}/{x}/{y}.png?key={key}",
        "HTTPS://TILES.EXAMPLE.COM/{z}/{x}/{y}.webp?key={key}"
    ));
    assert!(same_xyz_template_origin(
        "https://{s}.tiles.example.com/{z}/{x}/{y}.png",
        "https://{s}.tiles.example.com/{z}/{x}/{y}.webp"
    ));
    assert!(same_xyz_template_origin(
        "https://a.tiles.example.com/{z}/{x}/{y}.png",
        "https://{s}.tiles.example.com/{z}/{x}/{y}.png"
    ));
    assert!(!same_xyz_template_origin(
        "http://tiles.example.com/{z}/{x}/{y}.png",
        "https://tiles.example.com/{z}/{x}/{y}.png"
    ));
    assert!(!same_xyz_template_origin(
        "https://evil.example.com/{z}/{x}/{y}.png",
        "https://tiles.example.com/{z}/{x}/{y}.png"
    ));
    // Backslash terminates authority under WHATWG http(s) URL parsing; a
    // `evil\@trusted` authority-confusion payload must NEVER match `trusted` or
    // be rewritten into `trusted` during persistence sanitization.
    assert!(!same_xyz_template_origin(
        "https://evil.example.com\\@tiles.example.com/{z}/{x}/{y}.png?key={key}",
        "https://tiles.example.com/{z}/{x}/{y}.png?key={key}"
    ));
    assert_eq!(
        sanitize_xyz_url_template_for_persistence(
            "https://evil.example.com\\@tiles.example.com/{z}/{x}/{y}.png?key={key}"
        )
        .as_deref(),
        Some("https://evil.example.com\\@tiles.example.com/{z}/{x}/{y}.png?key={key}")
    );
}
