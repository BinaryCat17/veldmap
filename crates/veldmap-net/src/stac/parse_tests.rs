use super::*;

#[test]
fn parses_3d_bbox_start_datetime_fallback_mgrs_and_nan_nodata() {
    let json: Value = serde_json::json!({
        "type": "FeatureCollection",
        "features": [{
            "type": "Feature",
            "id": "ITEM_3D",
            "collection": "cop-dem-glo-30",
            "bbox": [7.5, 45.8, 120.0, 9.2, 47.1, 4500.0],
            "geometry": {
                "type": "Point",
                "coordinates": [8.5, 46.5]
            },
            "properties": {
                "datetime": null,
                "start_datetime": "2024-06-01T00:00:00Z",
                "mgrs:utm_zone": 32,
                "mgrs:latitude_band": "T",
                "mgrs:grid_square": "MS"
            },
            "assets": {
                "data": {
                    "href": "https://example.org/dem.tif",
                    "raster:bands": [{"nodata": "NaN", "scale": 1.0}]
                }
            }
        }]
    });
    let parsed = parse_search_response(&json, "https://stac.example.org/v1/search").expect("parse");
    assert_eq!(parsed.items.len(), 1);
    let item = &parsed.items[0];
    assert_eq!(item.bbox, Some([7.5, 45.8, 9.2, 47.1]));
    assert_eq!(item.datetime.as_deref(), Some("2024-06-01T00:00:00Z"));
    assert_eq!(item.mgrs_tile.as_deref(), Some("32TMS"));
    assert!(item.assets[0].raster_bands[0].nodata.unwrap().is_nan());
    let geom = item.geometry.clone().expect("parsed point geometry");
    let payload = build_search_payload(
        "cop-dem-glo-30",
        &StacSearchQuery {
            intersects: Some(geom),
            ..StacSearchQuery::default()
        },
    );
    assert_eq!(
        payload.get("intersects").and_then(|v| v.get("type")),
        Some(&Value::String("Point".to_owned()))
    );
}

#[test]
fn build_search_payload_omits_non_finite_bbox_and_defaults_cloud_cover_none() {
    let q = StacSearchQuery {
        bbox: Some([f64::NAN, 0.0, 1.0, 1.0]),
        ..StacSearchQuery::default()
    };
    let payload = build_search_payload("sentinel-1-grd", &q);
    assert!(payload.get("bbox").is_none());
    assert!(payload.get("query").is_none());
}

#[test]
fn parses_stac11_bands_processing_level_scl_and_skips_visual_for_spectral() {
    let json: Value = serde_json::json!({
        "type": "FeatureCollection",
        "features": [{
            "type": "Feature",
            "id": "S2A_32TMS_20240715_0_L2A",
            "collection": "custom-collection",
            "bbox": [7.5, 45.8, 9.2, 47.1],
            "properties": {
                "datetime": "2024-07-15T10:20:30Z",
                "platform": "sentinel-2a",
                "s2:product_type": null,
                "s2:processing_level": "level-2a",
                "eo:cloud_cover": 4.2
            },
            "assets": {
                "visual": {
                    "href": "https://example.org/TCI.tif",
                    "type": "image/tiff; application=geotiff; profile=cloud-optimized",
                    "roles": ["visual"],
                    "eo:bands": [
                        {"common_name": "red"},
                        {"common_name": "green"},
                        {"common_name": "blue"}
                    ]
                },
                "nir08": {
                    "href": "https://example.org/B8A.tif",
                    "type": "image/tiff; application=geotiff; profile=cloud-optimized",
                    "roles": ["data", "reflectance"],
                    "eo:bands": [{"name": "B8A", "common_name": "nir08"}]
                },
                "nir": {
                    "href": "https://example.org/B08.tif",
                    "type": "image/tiff; application=geotiff; profile=cloud-optimized",
                    "roles": ["data", "reflectance"],
                    "eo:bands": [{"name": "B08", "common_name": "nir"}],
                    "raster:bands": [{"scale": 0.0001, "offset": -0.1, "nodata": 0, "unit": "reflectance"}]
                },
                "B04_10m": {
                    "href": "https://example.org/B04.tif",
                    "type": "image/tiff; application=geotiff; profile=cloud-optimized",
                    "roles": ["data"],
                    "bands": [{
                        "name": "B04",
                        "eo:common_name": "red",
                        "raster:scale": 0.0001,
                        "raster:offset": -0.1,
                        "nodata": 0,
                        "unit": "reflectance"
                    }]
                },
                "SCL_20m": {
                    "href": "https://example.org/SCL.tif",
                    "type": "image/tiff; application=geotiff; profile=cloud-optimized",
                    "roles": ["data", "scl"]
                }
            }
        }, {
            "type": "Feature",
            "id": "S2_COLLECTION_FALLBACK",
            "collection": "sentinel-2-l2a",
            "properties": {"datetime": "2024-07-15T10:20:30Z"},
            "assets": {}
        }]
    });
    let parsed = parse_search_response(&json, "https://stac.example.org/v1/search").expect("parse");
    let item = &parsed.items[0];
    assert_eq!(item.processing_level.as_deref(), Some("level-2a"));
    assert_eq!(item.platform.as_deref(), Some("sentinel-2a"));
    // Collection fallback still works when explicit properties are absent.
    assert_eq!(
        parsed.items[1].processing_level.as_deref(),
        Some("L2A (BOA)")
    );
    // Prefer 10m nir/B08 over 20m nir08/B8A.
    let nir = item
        .find_band_asset(&["nir", "b08", "nir08", "b8a"])
        .expect("find nir");
    assert_eq!(nir.key, "nir");
    assert!(nir.eo_bands.iter().any(|b| b == "nir"));
    assert!(nir.eo_bands.iter().any(|b| b == "B08"));
    // STAC 1.1 `bands` with `eo:common_name` resolves `B04_10m` and skips `visual` TCI!
    let red = item.find_band_asset(&["red", "b04"]).expect("find red");
    assert_eq!(red.key, "B04_10m");
    assert!(red.eo_bands.iter().any(|b| b == "red"));
    assert_eq!(red.raster_bands.len(), 1);
    assert_eq!(red.raster_bands[0].scale, Some(0.0001));
    assert_eq!(red.raster_bands[0].offset, Some(-0.1));
    assert_eq!(red.raster_bands[0].nodata, Some(0.0));
    // `SCL_20m` + `roles: ["scl"]` detected cleanly.
    let scl = item.scl_asset().expect("find scl");
    assert_eq!(scl.key, "SCL_20m");
    assert!(scl.is_scl_asset());
}

#[test]
fn parse_stac_item_sanitizes_self_href_and_ignores_relative_or_non_self_links() {
    let json = serde_json::json!({
        "type": "FeatureCollection",
        "features": [
            {
                "type": "Feature",
                "id": "S2_WITH_SELF",
                "links": [
                    {"rel": "parent", "href": "https://stac.example.org/collections/s2"},
                    {"rel": "SELF", "href": "https://user:secret@stac.example.org/items/s2?sig=abc#frag"}
                ],
                "properties": {"datetime": "2026-10-01T10:00:00Z"},
                "assets": {}
            },
            {
                "type": "Feature",
                "id": "S2_RELATIVE_SELF",
                "links": [
                    {"rel": "self", "href": "/collections/s2/items/rel"}
                ],
                "properties": {"datetime": "2026-10-01T10:00:00Z"},
                "assets": {}
            }
        ]
    });
    let parsed = parse_search_response(&json, "https://stac.example.org/v1/search").expect("parse");
    assert_eq!(
        parsed.items[0].self_href.as_deref(),
        Some("https://stac.example.org/items/s2")
    );
    assert_eq!(parsed.items[1].self_href, None);
}

#[test]
fn build_search_payload_emits_sortby_only_when_requested_and_parses_next_links() {
    let base = build_search_payload("sentinel-2-l2a", &StacSearchQuery::default());
    assert!(base.get("sortby").is_none());

    let newest = build_search_payload(
        "sentinel-2-l2a",
        &StacSearchQuery {
            sort_by: Some(StacSortBy::Newest),
            ..StacSearchQuery::default()
        },
    );
    assert_eq!(
        newest["sortby"],
        serde_json::json!([{"field": "properties.datetime", "direction": "desc"}])
    );

    let cloud = build_search_payload(
        "sentinel-2-l2a",
        &StacSearchQuery {
            sort_by: Some(StacSortBy::LeastCloud),
            ..StacSearchQuery::default()
        },
    );
    assert_eq!(
        cloud["sortby"],
        serde_json::json!([{"field": "properties.eo:cloud_cover", "direction": "asc"}])
    );

    // Relative GET next link resolves against request_url.
    let get_resp = serde_json::json!({
        "type": "FeatureCollection",
        "features": [],
        "links": [
            {"rel": "next", "href": "/v1/search?token=abc"}
        ]
    });
    let parsed_get =
        parse_search_response(&get_resp, "https://stac.example.org/v1/search").expect("parse get");
    let next = parsed_get.next_link.expect("next link");
    assert_eq!(next.href, "https://stac.example.org/v1/search?token=abc");
    assert_eq!(next.method, StacNextMethod::Get);
    assert!(!next.merge);

    // POST next link with body + merge: true (AWS Earth Search style).
    let post_resp = serde_json::json!({
        "type": "FeatureCollection",
        "features": [],
        "links": [
            {
                "rel": "next",
                "href": "https://stac.example.org/v1/search",
                "method": "POST",
                "merge": true,
                "body": {"next": "cursor-2"}
            }
        ]
    });
    let parsed_post = parse_search_response(&post_resp, "https://stac.example.org/v1/search")
        .expect("parse post");
    let next_post = parsed_post.next_link.expect("post next link");
    assert_eq!(next_post.method, StacNextMethod::Post);
    assert!(next_post.merge);
    assert!(next_post.body.as_deref().unwrap().contains("cursor-2"));
}

#[test]
fn build_search_payload_emits_ids_fields_exclude_and_grid_code() {
    let payload = build_search_payload(
        "sentinel-2-l2a",
        &StacSearchQuery {
            max_cloud_cover: Some(25.0),
            grid_code: Some("MGRS-32TLS".to_owned()),
            ids: Some(vec![
                "S2A_1".to_owned(),
                "  ".to_owned(),
                "S2B_2".to_owned(),
            ]),
            fields_exclude: vec!["assets".to_owned(), "geometry".to_owned()],
            ..StacSearchQuery::default()
        },
    );
    assert_eq!(payload["ids"], serde_json::json!(["S2A_1", "S2B_2"]));
    assert_eq!(
        payload["fields"],
        serde_json::json!({"exclude": ["assets", "geometry"]})
    );
    assert_eq!(
        payload["query"],
        serde_json::json!({
            "eo:cloud_cover": { "lte": 25.0 },
            "grid:code": { "eq": "MGRS-32TLS" }
        })
    );
}

#[test]
fn build_search_payload_emits_fields_include_and_exclude_combinations() {
    // Empty or whitespace-only include/exclude omits "fields" completely.
    let empty = build_search_payload(
        "sentinel-2-l2a",
        &StacSearchQuery {
            fields_include: vec!["  ".to_owned()],
            fields_exclude: vec!["".to_owned()],
            ..StacSearchQuery::default()
        },
    );
    assert!(empty.get("fields").is_none());

    // Include-only emits {"include": [...]} without "exclude".
    let include_only = build_search_payload(
        "sentinel-2-l2a",
        &StacSearchQuery {
            fields_include: vec![" id ".to_owned(), "  ".to_owned(), "properties".to_owned()],
            ..StacSearchQuery::default()
        },
    );
    assert_eq!(
        include_only["fields"],
        serde_json::json!({"include": ["id", "properties"]})
    );

    // Both include and exclude emit both keys together.
    let both = build_search_payload(
        "sentinel-2-l2a",
        &StacSearchQuery {
            fields_include: vec![
                "id".to_owned(),
                "collection".to_owned(),
                "bbox".to_owned(),
                "properties".to_owned(),
            ],
            fields_exclude: vec![
                "assets".to_owned(),
                "geometry".to_owned(),
                "links".to_owned(),
                "stac_extensions".to_owned(),
            ],
            ..StacSearchQuery::default()
        },
    );
    assert_eq!(
        both["fields"],
        serde_json::json!({
            "include": ["id", "collection", "bbox", "properties"],
            "exclude": ["assets", "geometry", "links", "stac_extensions"]
        })
    );
}

#[test]
fn earthsearch_boa_offset_applied_normalizes_optical_reflectance_only() {
    let make_feature = |id: &str, boa_applied: Option<bool>| {
        let mut props = serde_json::json!({
            "datetime": "2025-07-12T10:20:31Z",
            "eo:cloud_cover": 8.5,
            "s2:nodata_pixel_percentage": 14.25
        });
        if let Some(flag) = boa_applied {
            props["earthsearch:boa_offset_applied"] = serde_json::json!(flag);
        }
        serde_json::json!({
            "type": "Feature",
            "id": id,
            "collection": "sentinel-2-l2a",
            "properties": props,
            "assets": {
                "red": {
                    "href": "https://example.org/B04.tif",
                    "roles": ["data", "reflectance"],
                    "raster:bands": [{"scale": 0.0001, "offset": -0.1, "nodata": 0}]
                },
                "green": {
                    "href": "https://example.org/B03.tif",
                    "roles": ["data", "reflectance"],
                    "raster:bands": [{"scale": 0.0001, "offset": -0.1, "nodata": 0}]
                },
                "blue": {
                    "href": "https://example.org/B02.tif",
                    "roles": ["data", "reflectance"],
                    "raster:bands": [{"scale": 0.0001, "offset": -0.1, "nodata": 0}]
                },
                "nir": {
                    "href": "https://example.org/B08.tif",
                    "roles": ["data", "reflectance"],
                    "raster:bands": [{"scale": 0.0001, "offset": -0.1, "nodata": 0}]
                },
                "scl": {
                    "href": "https://example.org/SCL.tif",
                    "roles": ["data", "scl"],
                    "raster:bands": [{"scale": 0.0001, "offset": -0.1, "nodata": 0}]
                },
                "aot": {
                    "href": "https://example.org/AOT.tif",
                    "roles": ["data"],
                    "raster:bands": [{"scale": 0.0001, "offset": -0.1, "nodata": 0}]
                },
                "wvp": {
                    "href": "https://example.org/WVP.tif",
                    "roles": ["data"],
                    "raster:bands": [{"scale": 0.0001, "offset": -0.1, "nodata": 0}]
                }
            }
        })
    };

    let json = serde_json::json!({
        "type": "FeatureCollection",
        "features": [
            make_feature("ES_APPLIED_TRUE", Some(true)),
            make_feature("ES_APPLIED_FALSE", Some(false)),
            make_feature("PC_ABSENT", None),
        ]
    });
    let parsed = parse_search_response(&json, "https://stac.example.org/v1/search").expect("parse");
    assert_eq!(parsed.items.len(), 3);

    let asset_offset = |item: &StacItem, key: &str| {
        item.assets
            .iter()
            .find(|a| a.key == key)
            .expect(key)
            .raster_bands[0]
            .offset
    };

    // 1. `earthsearch:boa_offset_applied: true` zeros `-0.1` on optical bands only.
    let applied = &parsed.items[0];
    assert_eq!(applied.nodata_percentage, Some(14.25));
    for key in ["red", "green", "blue", "nir"] {
        assert_eq!(
            asset_offset(applied, key),
            Some(0.0),
            "optical band {key} must have duplicate -0.1 BOA offset zeroed"
        );
    }
    for key in ["scl", "aot", "wvp"] {
        assert_eq!(
            asset_offset(applied, key),
            Some(-0.1),
            "non-reflectance asset {key} must remain untouched"
        );
    }

    // 2. `earthsearch:boa_offset_applied: false` preserves `-0.1`.
    let not_applied = &parsed.items[1];
    for key in ["red", "green", "blue", "nir", "scl", "aot", "wvp"] {
        assert_eq!(asset_offset(not_applied, key), Some(-0.1));
    }

    // 3. Absent `earthsearch:boa_offset_applied` (Planetary Computer / CDSE / raw ESA / c1-l2a) preserves `-0.1`.
    let absent = &parsed.items[2];
    for key in ["red", "green", "blue", "nir", "scl", "aot", "wvp"] {
        assert_eq!(asset_offset(absent, key), Some(-0.1));
    }
}

#[test]
fn parses_sentinel2_c1_l2a_snow_cirrus_shadow_and_harmonized_boa_offset() {
    let json = serde_json::json!({
        "type": "FeatureCollection",
        "features": [{
            "type": "Feature",
            "id": "S2A_T37TFM_20261202T082227_L2A",
            "collection": "sentinel-2-c1-l2a",
            "bbox": [40.290518, 45.937784, 41.755571, 46.946159],
            "properties": {
                "datetime": "2026-12-02T08:27:09.853Z",
                "platform": "sentinel-2a",
                "grid:code": "MGRS-37TFM",
                "eo:cloud_cover": 0.178606,
                "s2:nodata_pixel_percentage": 1.820266,
                "s2:snow_ice_percentage": 92.985767,
                "s2:thin_cirrus_percentage": 0.061041,
                "s2:cloud_shadow_percentage": 0.25
            },
            "assets": {
                "red": {
                    "href": "https://e84-earth-search-sentinel-data.s3.us-west-2.amazonaws.com/sentinel-2-c1-l2a/37/T/FM/2026/12/S2A_T37TFM_20261202T082227_L2A/B04.tif",
                    "type": "image/tiff; application=geotiff; profile=cloud-optimized",
                    "roles": ["data", "reflectance"],
                    "raster:bands": [{"nodata": 0, "data_type": "uint16", "spatial_resolution": 10, "scale": 0.0001, "offset": -0.1}]
                }
            }
        }]
    });
    let parsed = parse_search_response(&json, "https://earth-search.aws.element84.com/v1/search")
        .expect("parse c1-l2a");
    assert_eq!(parsed.items.len(), 1);
    let item = &parsed.items[0];
    assert_eq!(item.collection.as_deref(), Some("sentinel-2-c1-l2a"));
    assert_eq!(item.mgrs_tile.as_deref(), Some("MGRS-37TFM"));
    assert!((item.cloud_cover.expect("cc") - 0.178606).abs() < 1e-4);
    assert!((item.nodata_percentage.expect("nd") - 1.820266).abs() < 1e-4);
    assert!((item.snow_ice_percentage.expect("snow") - 92.985_76).abs() < 1e-3);
    assert!((item.thin_cirrus_percentage.expect("cirrus") - 0.061041).abs() < 1e-4);
    assert!((item.cloud_shadow_percentage.expect("shadow") - 0.25).abs() < 1e-4);
    assert_eq!(item.assets[0].raster_bands[0].scale, Some(0.0001));
    assert_eq!(item.assets[0].raster_bands[0].offset, Some(-0.1));
}
