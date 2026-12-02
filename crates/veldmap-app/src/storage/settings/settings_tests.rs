use veldmap_net::StacAuth;
use veldmap_storage::test_support::TestTempDir;

use super::*;

#[test]
fn settings_round_trip_and_redact_api_key_userinfo_and_query_in_debug() {
    let dir = TestTempDir::new("settings-rt");
    let paths = StoragePaths::with_root(dir.path());

    let mut settings = AppSettings {
        active_basemap: BasemapSelection::CustomXyz,
        gibs_date: " 2024-08-15 ".to_owned(),
        xyz: XyzSettings::from_single_profile(XyzProfile {
            name: "My Tile Server".to_owned(),
            url_template:
                "https://alice:pw@tiles.example.com/{z}/{x}/{y}.png?inline=leak-me&key={key}"
                    .to_owned(),
            api_key: "super-secret-token-123".to_owned(),
            tms_flip_y: true,
            max_level: 99, // clamped to CUSTOM_MAX_LEVEL_MAX (20)
            attribution: "Example".to_owned(),
        }),
        disk_cache_max_mb: 256,
        show_graticule: false,
        ..AppSettings::default()
    };

    let dbg = format!("{settings:?}");
    assert!(!dbg.contains("super-secret-token-123"));
    assert!(!dbg.contains("alice:pw"));
    assert!(!dbg.contains("leak-me"));
    assert!(dbg.contains("<redacted>"));

    settings.save(&paths).expect("save settings");
    let loaded = AppSettings::load_or_default(&paths);
    settings.normalize();
    assert_eq!(loaded, settings);
    assert_eq!(loaded.gibs_date, "2024-08-15");
    assert_eq!(
        loaded
            .xyz
            .active_profile()
            .expect("active profile")
            .max_level,
        *CUSTOM_MAX_LEVEL_RANGE.end()
    );
}

#[test]
fn corrupt_json_backs_up_file_and_unknown_basemap_variant_is_forward_compatible() {
    let dir = TestTempDir::new("settings-recovery");
    let paths = StoragePaths::with_root(dir.path());
    let settings_path = paths.settings_path();
    std::fs::create_dir_all(settings_path.parent().expect("parent")).expect("mkdir");

    std::fs::write(&settings_path, b"{not valid json").expect("write corrupt");
    let loaded = AppSettings::load_or_default(&paths);
    assert_eq!(loaded, AppSettings::default());
    let backup = settings_path.with_extension("json.corrupt");
    assert_eq!(
        std::fs::read(&backup).expect("backup preserved"),
        b"{not valid json"
    );

    std::fs::write(
        &settings_path,
        br#"{"version":1,"active_basemap":"future_provider_v9","disk_cache_max_mb":999999,"gibs_date":"   "}"#,
    )
    .expect("write forward-compat json");
    let _ = std::fs::remove_file(&backup);
    let compat = AppSettings::load_or_default(&paths);
    assert!(
        !backup.exists(),
        "additive v1 unknown fields must not trigger .corrupt"
    );
    assert_eq!(compat.version, SETTINGS_SCHEMA_VERSION);
    assert_eq!(compat.active_basemap, BasemapSelection::BundledBlueMarble);
    assert_eq!(compat.disk_cache_max_mb, MAX_DISK_CACHE_MAX_MB);
    assert_eq!(compat.gibs_date, DEFAULT_GIBS_DATE);
    assert!(compat.show_graticule);

    // Newer major schema version (> 1) must NOT trigger `.corrupt` and reports unsupported version.
    std::fs::write(
        &settings_path,
        br#"{"version":2,"active_basemap":"bundled_blue_marble"}"#,
    )
    .expect("write v2 settings");
    let v2 = AppSettings::load_or_default_checked(&paths);
    assert!(!backup.exists(), "version 2 must not trigger .corrupt");
    assert!(settings_path.exists());
    assert_eq!(v2.unsupported_future_version, Some(2));

    // Missing "version", "version": 0, and non-string enum JSON all trigger `.corrupt` backup.
    for (case, bad_json) in [
        (
            "missing_version",
            br#"{"active_basemap":"bundled_blue_marble"}"#.as_slice(),
        ),
        (
            "version_zero",
            br#"{"version":0,"active_basemap":"bundled_blue_marble"}"#.as_slice(),
        ),
        (
            "non_string_enum",
            br#"{"version":1,"active_basemap":123}"#.as_slice(),
        ),
    ] {
        let _ = std::fs::remove_file(&backup);
        std::fs::write(&settings_path, bad_json).expect("write rejected settings json");
        let recovered = AppSettings::load_or_default(&paths);
        assert_eq!(recovered, AppSettings::default(), "case {case}");
        assert_eq!(
            std::fs::read(&backup).expect("rejected settings backup preserved"),
            bad_json,
            "case {case}"
        );
    }
}

#[test]
fn basemap_draft_preserves_unrelated_app_settings_and_validates_partial_edits() {
    let mut settings = AppSettings {
        show_graticule: false,
        ..AppSettings::default()
    };
    let mut draft = AppSettingsDraft::from_settings(&settings);
    draft.active_basemap = BasemapSelection::EoxSentinel2Cloudless;
    draft.disk_cache_max_mb = 1024;

    // Applying basemap draft must leave unrelated `show_graticule` intact.
    draft.apply_into(&mut settings);
    assert!(!settings.show_graticule);
    assert_eq!(
        settings.active_basemap,
        BasemapSelection::EoxSentinel2Cloudless
    );
    assert_eq!(settings.disk_cache_max_mb, 1024);

    // Applying draft with an invalid GIBS date while GIBS VIIRS is inactive
    // preserves the existing valid GIBS date instead of persisting a typo.
    let prev_date = settings.gibs_date.clone();
    draft.gibs_date = "not-a-date".to_owned();
    draft.disk_cache_max_mb = 2048;
    draft.apply_into(&mut settings);
    assert_eq!(settings.gibs_date, prev_date);
    assert_eq!(settings.disk_cache_max_mb, 2048);

    // Saving a valid named BYOK XYZ profile while CustomXyz is inactive persists it.
    draft.xyz.add_profile();
    draft.xyz.ensure_active_profile_mut().url_template =
        "https://tiles.example.org/{z}/{x}/{y}.png".to_owned();
    draft.apply_into(&mut settings);
    assert_eq!(
        settings
            .xyz
            .active_profile()
            .expect("saved profile")
            .url_template,
        "https://tiles.example.org/{z}/{x}/{y}.png"
    );

    // A half-typed invalid URL while CustomXyz is inactive must preserve
    // the existing saved BYOK XYZ profiles.
    let saved_xyz = settings.xyz.clone();
    draft.xyz.ensure_active_profile_mut().url_template =
        "https://incomplete-no-placeholders".to_owned();
    draft.xyz.ensure_active_profile_mut().name = "Half-typed".to_owned();
    draft.apply_into(&mut settings);
    assert_eq!(settings.xyz, saved_xyz);

    // Intentionally clearing the URL to empty while CustomXyz is inactive
    // IS applied (trimmed) so the user can clear a saved profile.
    draft.xyz.ensure_active_profile_mut().url_template = "   ".to_owned();
    draft.apply_into(&mut settings);
    assert!(
        settings
            .xyz
            .active_profile()
            .expect("cleared profile")
            .url_template
            .is_empty()
    );
}

#[test]
fn gpu_tile_cache_cap_clamps_persists_and_defaults_when_omitted() {
    let mut settings = AppSettings::default();
    assert_eq!(settings.gpu_tile_cache_max_mb, None);
    assert_eq!(settings.gpu_tile_cache_override_bytes(), None);

    settings.gpu_tile_cache_max_mb = Some(16);
    settings.normalize();
    assert_eq!(settings.gpu_tile_cache_max_mb, Some(MIN_GPU_CACHE_MAX_MB));
    assert_eq!(
        settings.gpu_tile_cache_override_bytes(),
        Some((MIN_GPU_CACHE_MAX_MB as usize) * 1024 * 1024)
    );

    settings.gpu_tile_cache_max_mb = Some(99_999);
    settings.normalize();
    assert_eq!(settings.gpu_tile_cache_max_mb, Some(MAX_GPU_CACHE_MAX_MB));
    assert_eq!(
        settings.gpu_tile_cache_override_bytes(),
        Some((MAX_GPU_CACHE_MAX_MB as usize) * 1024 * 1024)
    );

    let mut draft = AppSettingsDraft::from_settings(&settings);
    draft.gpu_tile_cache_max_mb = Some(768);
    draft.apply_into(&mut settings);
    assert_eq!(settings.gpu_tile_cache_max_mb, Some(768));

    // Minimal v1 settings JSON omitting optional fields deserializes cleanly to defaults.
    let dir = TestTempDir::new("settings-minimal-gpu");
    let paths = StoragePaths::with_root(dir.path());
    let settings_path = paths.settings_path();
    std::fs::create_dir_all(settings_path.parent().expect("parent")).expect("mkdir");
    std::fs::write(
        &settings_path,
        r#"{"version":1,"active_basemap":"bundled_blue_marble"}"#,
    )
    .expect("write minimal v1 settings");
    let loaded = AppSettings::load_or_default(&paths);
    assert_eq!(loaded.gpu_tile_cache_max_mb, None);
    assert_eq!(loaded.stac, StacSettings::default());
    assert!(loaded.show_graticule);
    assert_eq!(loaded.disk_cache_max_mb, DEFAULT_DISK_CACHE_MAX_MB);
    assert_eq!(loaded.gibs_date, DEFAULT_GIBS_DATE);
}

#[test]
fn stac_settings_round_trip_and_redact_secrets_in_debug() {
    let dir = TestTempDir::new("settings-stac");
    let paths = StoragePaths::with_root(dir.path());

    let mut settings = AppSettings::default();
    let mut draft = AppSettingsDraft::from_settings(&settings);
    draft.stac = StacSettings {
        profiles: vec![
            StacProfile {
                name: "Primary Corp".to_owned(),
                endpoint: "https://user:pw@stac.example.org/v1?sig=hidden-query".to_owned(),
                collection: "sentinel-2-l2a".to_owned(),
                auth_kind: StacAuthKind::Bearer,
                auth_header_name: "x-api-key".to_owned(),
                auth_secret: "stac-bearer-secret-xyz".to_owned(),
            },
            StacProfile {
                name: "Planetary".to_owned(),
                endpoint: "https://planetary.example.org/api/stac/v1".to_owned(),
                collection: "landsat-c2-l2".to_owned(),
                auth_kind: StacAuthKind::SasQuery,
                auth_header_name: "x-api-key".to_owned(),
                auth_secret: "sv=2024&sig=second-secret".to_owned(),
            },
        ],
        active_profile: 0,
    };
    draft.apply_into(&mut settings);

    let dbg = format!("{settings:?}");
    assert!(!dbg.contains("stac-bearer-secret-xyz"));
    assert!(!dbg.contains("second-secret"));
    assert!(!dbg.contains("user:pw"));
    assert!(!dbg.contains("hidden-query"));
    assert!(dbg.contains("<redacted>"));

    settings.save(&paths).expect("save stac settings");
    let loaded = AppSettings::load_or_default(&paths);
    assert_eq!(loaded.stac, settings.stac);
    assert_eq!(loaded.stac.profiles.len(), 2);
    assert_eq!(
        loaded.stac.to_stac_auth(),
        StacAuth::Bearer("stac-bearer-secret-xyz".to_owned())
    );
    assert_eq!(
        loaded
            .stac
            .profile_matching_origin("https://planetary.example.org/items/x")
            .map(|p| p.name.as_str()),
        Some("Planetary")
    );
}

#[test]
fn stac_settings_forward_compat_validation_and_secret_scrub() {
    // Unknown future StacAuthKind deserializes forward-compatibly to None (scrubbing secret).
    let dir = TestTempDir::new("settings-stac-compat");
    let paths = StoragePaths::with_root(dir.path());
    let settings_path = paths.settings_path();
    std::fs::create_dir_all(settings_path.parent().expect("parent")).expect("mkdir");
    std::fs::write(
        &settings_path,
        br#"{"version":1,"stac":{"profiles":[{"endpoint":"  https://stac.example/v1  ","auth_kind":"sigv4_future","auth_secret":"leftover"}]}}"#,
    )
    .expect("write future auth");
    let loaded = AppSettings::load_or_default(&paths);
    assert_eq!(loaded.stac.profiles.len(), 1);
    let p0 = &loaded.stac.profiles[0];
    assert_eq!(p0.auth_kind, StacAuthKind::None);
    assert_eq!(p0.endpoint, "https://stac.example/v1");
    assert!(
        p0.auth_secret.is_empty(),
        "switching/falling back to None must scrub auth_secret"
    );

    // Invalid STAC endpoint or forbidden header fails validation and does not
    // clobber previously saved valid STAC settings via AppSettingsDraft.
    let mut settings = loaded;
    let saved = settings.stac.clone();
    let mut draft = AppSettingsDraft::from_settings(&settings);
    draft.stac.ensure_active_profile_mut().endpoint = "ftp://not-http.example/v1".to_owned();
    assert!(draft.stac.validation_error().is_some());
    draft.apply_into(&mut settings);
    assert_eq!(settings.stac, saved);

    let prof = draft.stac.ensure_active_profile_mut();
    prof.endpoint = "https://stac.example/v1".to_owned();
    prof.auth_kind = StacAuthKind::ApiKey;
    for forbidden in ["Range", "Content-Type", "Accept"] {
        draft.stac.ensure_active_profile_mut().auth_header_name = forbidden.to_owned();
        assert!(
            draft.stac.validation_error().is_some(),
            "expected protocol-owned header '{forbidden}' to fail validation"
        );
    }
    draft.stac.ensure_active_profile_mut().auth_header_name = "x-api-key".to_owned();
    assert!(draft.stac.validation_error().is_none());

    // Changing auth kind scrubs previous secret; keeping the same mode preserves it.
    let mut profile = StacProfile {
        auth_kind: StacAuthKind::Bearer,
        auth_secret: "bearer-secret".to_owned(),
        ..StacProfile::default()
    };
    profile.set_auth_kind(StacAuthKind::Bearer);
    assert_eq!(profile.auth_secret, "bearer-secret");
    profile.set_auth_kind(StacAuthKind::SasQuery);
    assert_eq!(profile.auth_kind, StacAuthKind::SasQuery);
    assert!(
        profile.auth_secret.is_empty(),
        "switching Bearer -> SasQuery must scrub secret"
    );
    profile.auth_secret = "sv=2024&sig=abc".to_owned();
    profile.set_auth_kind(StacAuthKind::ApiKey);
    assert!(
        profile.auth_secret.is_empty(),
        "switching SasQuery -> ApiKey must scrub secret"
    );
}

#[test]
fn offline_mode_setting_round_trips_defaults_false_and_eox_label_marks_non_commercial() {
    let dir = TestTempDir::new("settings-offline-eox");
    let paths = StoragePaths::with_root(dir.path());
    let settings_path = paths.settings_path();
    std::fs::create_dir_all(settings_path.parent().expect("parent")).expect("mkdir");

    // Minimal v1 settings.json omitting `offline_mode` defaults to false.
    std::fs::write(
        &settings_path,
        r#"{"version":1,"active_basemap":"eox_sentinel2_cloudless"}"#,
    )
    .expect("write v1 settings");
    let loaded = AppSettings::load_or_default(&paths);
    assert!(!loaded.offline_mode);

    // Enabling offline_mode via AppSettingsDraft persists cleanly across save/load.
    let mut settings = loaded;
    let mut draft = AppSettingsDraft::from_settings(&settings);
    draft.offline_mode = true;
    draft.apply_into(&mut settings);
    assert!(settings.offline_mode);
    settings.save(&paths).expect("save offline_mode");
    let reloaded = AppSettings::load_or_default(&paths);
    assert!(reloaded.offline_mode);

    // EOX Sentinel-2 Cloudless UI label must explicitly indicate Non-Commercial terms.
    assert!(
        BasemapSelection::EoxSentinel2Cloudless
            .label()
            .contains("Non-Commercial"),
        "expected EOX label to clearly note Non-Commercial license, got: {}",
        BasemapSelection::EoxSentinel2Cloudless.label()
    );
}

#[test]
fn byok_xyz_profile_origin_fencing_blocks_cross_origin_key_exfiltration() {
    let xyz = XyzSettings {
        profiles: vec![XyzProfile {
            name: "Cadastral".to_owned(),
            url_template: "https://{s}.cad.example.org/{z}/{x}/{y}.webp?key={key}".to_owned(),
            api_key: "private-byok-key-999".to_owned(),
            tms_flip_y: false,
            max_level: 18,
            attribution: "Cadastre".to_owned(),
        }],
        active_profile: 0,
    };

    // Matching name + matching origin attaches the private BYOK key.
    assert_eq!(
        resolve_xyz_overlay_api_key(
            "https://{s}.cad.example.org/{z}/{x}/{y}.webp?layers=parcels&key={key}",
            Some("Cadastral"),
            &xyz,
        ),
        "private-byok-key-999"
    );

    // Matching name with DIFFERENT origin (attacker .veldmap.json) MUST NOT attach key.
    assert_eq!(
        resolve_xyz_overlay_api_key(
            "https://evil.attacker.test/{z}/{x}/{y}.png?key={key}",
            Some("Cadastral"),
            &xyz,
        ),
        ""
    );

    // HTTP downgrade on same hostname MUST NOT attach key.
    assert_eq!(
        resolve_xyz_overlay_api_key(
            "http://{s}.cad.example.org/{z}/{x}/{y}.webp?key={key}",
            Some("Cadastral"),
            &xyz,
        ),
        ""
    );

    // Imported project fencing strips untrusted `profile_name` when origin mismatches,
    // while preserving it when both name and origin match local settings.
    let mut untrusted_name = Some("Cadastral".to_owned());
    sanitize_imported_xyz_overlay_profile(
        "https://evil.attacker.test/{z}/{x}/{y}.png?key={key}",
        &mut untrusted_name,
        &xyz,
    );
    assert_eq!(untrusted_name, None);

    let mut trusted_name = Some("Cadastral".to_owned());
    sanitize_imported_xyz_overlay_profile(
        "https://a.cad.example.org/{z}/{x}/{y}.webp?layers=labels&key={key}",
        &mut trusted_name,
        &xyz,
    );
    assert_eq!(trusted_name.as_deref(), Some("Cadastral"));
}

#[test]
fn geocoder_settings_defaults_disabled_and_round_trips() {
    let dir = TestTempDir::new("settings-geocoder");
    let paths = StoragePaths::with_root(dir.path());

    let mut settings = AppSettings::default();
    assert!(!settings.geocoder.enabled);
    assert_eq!(
        settings.geocoder.base_url,
        veldmap_net::DEFAULT_NOMINATIM_BASE_URL
    );

    let mut draft = AppSettingsDraft::from_settings(&settings);
    draft.geocoder.enabled = true;
    draft.geocoder.base_url = "https://nominatim.example.org/".to_owned();
    draft.geocoder.user_agent = "MyVeldMap/1.0".to_owned();
    assert!(draft.geocoder.validation_error().is_none());
    draft.apply_into(&mut settings);

    settings.save(&paths).expect("save geocoder settings");
    let loaded = AppSettings::load_or_default(&paths);
    assert!(loaded.geocoder.enabled);
    assert_eq!(loaded.geocoder.base_url, "https://nominatim.example.org");
    assert_eq!(loaded.geocoder.user_agent, "MyVeldMap/1.0");
    let net_cfg = loaded.geocoder.to_net_config();
    assert!(net_cfg.enabled);
    assert_eq!(net_cfg.user_agent, "MyVeldMap/1.0");

    // Invalid draft base_url does not overwrite saved valid settings.
    let mut bad_draft = AppSettingsDraft::from_settings(&loaded);
    bad_draft.geocoder.base_url = "ftp://bad.example".to_owned();
    assert!(bad_draft.geocoder.validation_error().is_some());
    let mut preserved = loaded.clone();
    bad_draft.apply_into(&mut preserved);
    assert_eq!(preserved.geocoder, loaded.geocoder);

    // Custom Debug redacts credentials/query strings embedded in base_url,
    // while normalize preserves trailing slashes inside query values.
    let mut secret_geo = GeocoderSettings {
        enabled: true,
        base_url: "https://user:s3cr3t@nominatim.example.org/search?key=tok/".to_owned(),
        user_agent: String::new(),
    };
    secret_geo.normalize();
    assert!(secret_geo.base_url.ends_with("?key=tok/"));
    let dbg = format!("{secret_geo:?}");
    assert!(!dbg.contains("s3cr3t"));
    assert!(!dbg.contains("key=tok"));
    assert!(dbg.contains("nominatim.example.org"));
}
