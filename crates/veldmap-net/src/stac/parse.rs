//! STAC `/search` JSON payload construction and Item/Asset/`raster:bands` parsing.

use serde_json::{Map, Value};
use veldmap_core::geo::{geojson_geometry_to_value, parse_geojson_geometry_value};

use super::types::{
    MAX_STAC_SEARCH_LIMIT, StacAsset, StacError, StacItem, StacNextLink, StacNextMethod,
    StacRasterBandMeta, StacSearchQuery, StacSearchResult, StacSortBy,
};

pub(super) fn build_search_payload(collection: &str, query: &StacSearchQuery) -> Value {
    let mut obj = Map::new();
    let col = collection.trim();
    if !col.is_empty() {
        obj.insert(
            "collections".to_owned(),
            Value::Array(vec![Value::String(col.to_owned())]),
        );
    }
    let limit = query.limit.clamp(1, MAX_STAC_SEARCH_LIMIT);
    obj.insert("limit".to_owned(), Value::from(limit as u64));

    if let Some(geom) = &query.intersects {
        obj.insert("intersects".to_owned(), geojson_geometry_to_value(geom));
    } else if let Some(bbox) = query.bbox
        && bbox.iter().all(|v| v.is_finite())
    {
        obj.insert(
            "bbox".to_owned(),
            serde_json::json!([bbox[0], bbox[1], bbox[2], bbox[3]]),
        );
    }

    if let Some(dt) = &query.datetime {
        let trimmed = dt.trim();
        if !trimmed.is_empty() {
            obj.insert("datetime".to_owned(), Value::String(trimmed.to_owned()));
        }
    }

    let mut query_filters = Map::new();
    if let Some(max_cc) = query.max_cloud_cover
        && max_cc.is_finite()
    {
        let clamped = f64::from(max_cc.clamp(0.0, 100.0));
        query_filters.insert(
            "eo:cloud_cover".to_owned(),
            serde_json::json!({ "lte": clamped }),
        );
    }
    if let Some(grid_code) = &query.grid_code {
        let trimmed = grid_code.trim();
        if !trimmed.is_empty() {
            query_filters.insert("grid:code".to_owned(), serde_json::json!({ "eq": trimmed }));
        }
    }
    if !query_filters.is_empty() {
        obj.insert("query".to_owned(), Value::Object(query_filters));
    }

    if let Some(ids) = &query.ids {
        let cleaned: Vec<Value> = ids
            .iter()
            .map(|id| id.trim())
            .filter(|id| !id.is_empty())
            .map(|id| Value::String(id.to_owned()))
            .collect();
        if !cleaned.is_empty() {
            obj.insert("ids".to_owned(), Value::Array(cleaned));
        }
    }

    let include: Vec<Value> = query
        .fields_include
        .iter()
        .map(|f| f.trim())
        .filter(|f| !f.is_empty())
        .map(|f| Value::String(f.to_owned()))
        .collect();
    let exclude: Vec<Value> = query
        .fields_exclude
        .iter()
        .map(|f| f.trim())
        .filter(|f| !f.is_empty())
        .map(|f| Value::String(f.to_owned()))
        .collect();
    if !include.is_empty() || !exclude.is_empty() {
        let mut fields = Map::new();
        if !include.is_empty() {
            fields.insert("include".to_owned(), Value::Array(include));
        }
        if !exclude.is_empty() {
            fields.insert("exclude".to_owned(), Value::Array(exclude));
        }
        obj.insert("fields".to_owned(), Value::Object(fields));
    }

    if let Some(sort_by) = query.sort_by {
        let (field, direction) = match sort_by {
            StacSortBy::Newest => ("properties.datetime", "desc"),
            StacSortBy::LeastCloud => ("properties.eo:cloud_cover", "asc"),
        };
        obj.insert(
            "sortby".to_owned(),
            serde_json::json!([{
                "field": field,
                "direction": direction,
            }]),
        );
    }

    Value::Object(obj)
}

fn parse_next_link(obj: &Map<String, Value>, request_url: &str) -> Option<StacNextLink> {
    let links = obj.get("links").and_then(Value::as_array)?;
    let base_url = reqwest::Url::parse(request_url).ok();
    for link in links {
        let Some(link_obj) = link.as_object() else {
            continue;
        };
        let Some(rel) = link_obj.get("rel").and_then(Value::as_str) else {
            continue;
        };
        if !rel.eq_ignore_ascii_case("next") {
            continue;
        }
        let Some(raw_href) = link_obj
            .get("href")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let resolved = match &base_url {
            Some(base) => {
                let Ok(joined) = base.join(raw_href) else {
                    continue;
                };
                joined.to_string()
            }
            None => raw_href.to_owned(),
        };
        if !crate::url::is_valid_http_endpoint(&resolved) {
            continue;
        }
        let method = match link_obj.get("method").and_then(Value::as_str) {
            Some(m) if m.eq_ignore_ascii_case("POST") => StacNextMethod::Post,
            Some(m) if m.eq_ignore_ascii_case("GET") => StacNextMethod::Get,
            None => StacNextMethod::Get,
            Some(_) => continue,
        };
        let body = match link_obj.get("body") {
            Some(v) if v.is_object() => serde_json::to_string(v).ok(),
            _ => None,
        };
        let merge = link_obj
            .get("merge")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        return Some(StacNextLink {
            href: resolved,
            method,
            body,
            merge,
        });
    }
    None
}

pub(super) fn parse_search_response(
    val: &Value,
    request_url: &str,
) -> Result<StacSearchResult, StacError> {
    let obj = val.as_object().ok_or_else(|| {
        StacError::InvalidJson("STAC response root is not a JSON object".to_owned())
    })?;
    let matched = obj
        .get("numberMatched")
        .and_then(Value::as_u64)
        .or_else(|| {
            obj.get("context")
                .and_then(|c| c.get("matched"))
                .and_then(Value::as_u64)
        });
    let features = obj
        .get("features")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            StacError::InvalidJson("STAC response missing 'features' array".to_owned())
        })?;

    let mut items = Vec::with_capacity(features.len());
    for feat in features {
        if let Some(item) = parse_stac_item(feat) {
            items.push(item);
        }
    }
    let next_link = parse_next_link(obj, request_url);
    Ok(StacSearchResult {
        items,
        matched,
        next_link,
    })
}

pub(super) fn parse_single_item_response(val: &Value) -> Result<StacItem, StacError> {
    parse_stac_item(val).ok_or_else(|| {
        StacError::InvalidJson("STAC item response missing required 'id' field".to_owned())
    })
}

/// Parse an RFC 7946 §5 2D (`[west, south, east, north]`) or 3D
/// (`[west, south, min_z, east, north, max_z]`) bounding box into finite 2D
/// WGS84 coordinates.
fn parse_item_bbox(obj: &Map<String, Value>) -> Option<[f64; 4]> {
    let arr = obj.get("bbox").and_then(Value::as_array)?;
    let coords = match arr.len() {
        4 => [
            arr[0].as_f64()?,
            arr[1].as_f64()?,
            arr[2].as_f64()?,
            arr[3].as_f64()?,
        ],
        6 => [
            arr[0].as_f64()?,
            arr[1].as_f64()?,
            arr[3].as_f64()?,
            arr[4].as_f64()?,
        ],
        _ => return None,
    };
    coords.iter().all(|v| v.is_finite()).then_some(coords)
}

fn parse_mgrs_tile(props: &Map<String, Value>) -> Option<String> {
    props
        .get("grid:code")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            let zone = props.get("mgrs:utm_zone").and_then(Value::as_u64)?;
            let lat_band = props.get("mgrs:latitude_band").and_then(Value::as_str)?;
            let sq = props.get("mgrs:grid_square").and_then(Value::as_str)?;
            Some(format!("{zone:02}{lat_band}{sq}"))
        })
        .or_else(|| {
            props
                .get("s2:mgrs_tile")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
}

fn infer_processing_level(
    props: Option<&Map<String, Value>>,
    collection: Option<&str>,
) -> Option<String> {
    props
        .and_then(|p| {
            ["s2:product_type", "processing:level", "s2:processing_level"]
                .into_iter()
                .find_map(|key| {
                    p.get(key)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                })
        })
        .or_else(|| {
            collection.and_then(|c| {
                let lower = c.to_ascii_lowercase();
                if lower.contains("l2a") {
                    Some("L2A (BOA)".to_owned())
                } else if lower.contains("l1c") {
                    Some("L1C (TOA)".to_owned())
                } else {
                    None
                }
            })
        })
}

fn parse_stac_item(val: &Value) -> Option<StacItem> {
    let obj = val.as_object()?;
    let id = obj.get("id")?.as_str()?.to_owned();
    let collection = obj
        .get("collection")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let self_href = obj
        .get("links")
        .and_then(Value::as_array)
        .and_then(|links| {
            links.iter().find_map(|link| {
                let rel = link.get("rel").and_then(Value::as_str)?;
                if !rel.eq_ignore_ascii_case("self") {
                    return None;
                }
                let href = link.get("href").and_then(Value::as_str)?;
                crate::url::sanitize_url_for_persistence(href)
            })
        });
    let props = obj.get("properties").and_then(Value::as_object);

    let datetime = props
        .and_then(|p| {
            p.get("datetime")
                .and_then(Value::as_str)
                .or_else(|| p.get("start_datetime").and_then(Value::as_str))
        })
        .map(str::to_owned);
    let cloud_cover = props
        .and_then(|p| p.get("eo:cloud_cover"))
        .and_then(Value::as_f64)
        .map(|v| v as f32);
    let parse_pct = |key: &str| {
        props
            .and_then(|p| p.get(key))
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
            .map(|v| (v as f32).clamp(0.0, 100.0))
    };
    let nodata_percentage = parse_pct("s2:nodata_pixel_percentage");
    let snow_ice_percentage = parse_pct("s2:snow_ice_percentage");
    let thin_cirrus_percentage = parse_pct("s2:thin_cirrus_percentage");
    let cloud_shadow_percentage = parse_pct("s2:cloud_shadow_percentage");
    let boa_offset_applied = props
        .and_then(|p| p.get("earthsearch:boa_offset_applied"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let platform = props
        .and_then(|p| p.get("platform"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mgrs_tile = props.and_then(parse_mgrs_tile);
    let processing_level = infer_processing_level(props, collection.as_deref());
    let bbox = parse_item_bbox(obj);
    let geometry = obj
        .get("geometry")
        .filter(|g| !g.is_null())
        .and_then(|g| parse_geojson_geometry_value(g).ok().flatten());

    let mut assets = Vec::new();
    if let Some(asset_map) = obj.get("assets").and_then(Value::as_object) {
        for (key, a_val) in asset_map {
            if let Some(asset) = parse_stac_asset(key, a_val, boa_offset_applied) {
                assets.push(asset);
            }
        }
    }
    assets.sort_by_key(|a| (asset_sort_rank(&a.key), a.key.clone()));

    Some(StacItem {
        id,
        collection,
        self_href,
        datetime,
        cloud_cover,
        nodata_percentage,
        snow_ice_percentage,
        thin_cirrus_percentage,
        cloud_shadow_percentage,
        platform,
        mgrs_tile,
        processing_level,
        bbox,
        geometry,
        assets,
    })
}

fn asset_sort_rank(key: &str) -> u8 {
    match key.to_ascii_lowercase().as_str() {
        "visual" | "tci" => 0,
        "data" => 1,
        "red" | "b04" => 2,
        "green" | "b03" => 3,
        "blue" | "b02" => 4,
        "nir" | "b08" => 5,
        "nir08" | "b8a" => 6,
        "swir16" | "b11" => 7,
        "swir22" | "b12" => 8,
        "scl" => 9,
        _ => 20,
    }
}

fn is_non_reflectance_asset(key: &str, roles: &[String]) -> bool {
    let lower = key.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "scl"
            | "visual"
            | "tci"
            | "aot"
            | "wvp"
            | "thumbnail"
            | "overview"
            | "preview"
            | "rendered_preview"
            | "info"
            | "metadata"
            | "granule_metadata"
            | "tileinfo_metadata"
            | "product_metadata"
            | "datastrip_metadata"
            | "cloud"
            | "snow"
    ) || lower.starts_with("scl_")
        || lower.starts_with("aot_")
        || lower.starts_with("wvp_")
    {
        return true;
    }
    roles.iter().any(|r| {
        r.eq_ignore_ascii_case("visual")
            || r.eq_ignore_ascii_case("overview")
            || r.eq_ignore_ascii_case("thumbnail")
            || r.eq_ignore_ascii_case("metadata")
            || r.eq_ignore_ascii_case("scl")
            || r.eq_ignore_ascii_case("cloud")
            || r.eq_ignore_ascii_case("snow")
    })
}

fn parse_stac_asset(key: &str, val: &Value, boa_offset_applied: bool) -> Option<StacAsset> {
    let obj = val.as_object()?;
    let href = obj.get("href")?.as_str()?.to_owned();
    let title = obj.get("title").and_then(Value::as_str).map(str::to_owned);
    let media_type = obj.get("type").and_then(Value::as_str).map(str::to_owned);
    let roles = obj
        .get("roles")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let eo_bands = obj
        .get("eo:bands")
        .or_else(|| obj.get("bands"))
        .and_then(Value::as_array)
        .map(|arr| {
            let mut out = Vec::new();
            for b in arr {
                for field in ["eo:common_name", "common_name", "name"] {
                    if let Some(s) = b.get(field).and_then(Value::as_str).map(str::trim)
                        && !s.is_empty()
                        && !out
                            .iter()
                            .any(|existing: &String| existing.eq_ignore_ascii_case(s))
                    {
                        out.push(s.to_owned());
                    }
                }
            }
            out
        })
        .unwrap_or_default();
    let gsd = obj.get("gsd").and_then(Value::as_f64);
    let mut raster_bands: Vec<StacRasterBandMeta> = obj
        .get("raster:bands")
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty())
        .or_else(|| obj.get("bands").and_then(Value::as_array))
        .map(|arr| arr.iter().filter_map(parse_raster_band_meta).collect())
        .unwrap_or_default();

    // Earth Search v1 Sentinel-2 L2A COGs with `earthsearch:boa_offset_applied: true`
    // already baked the ESA PB 04.00+ `-1000` DN (-0.1 reflectance) BOA offset into the
    // COG pixels during JP2->COG conversion while still reporting `offset: -0.1` in
    // `raster:bands`. Zero that duplicate offset strictly on optical reflectance assets.
    if boa_offset_applied && !is_non_reflectance_asset(key, &roles) {
        for band in &mut raster_bands {
            let is_optical_scale = band.scale.is_some_and(|s| (s - 0.0001).abs() < 1e-6);
            let has_boa_offset = band.offset.is_some_and(|o| (-0.15..=-0.05).contains(&o));
            if is_optical_scale && has_boa_offset {
                band.offset = Some(0.0);
            }
        }
    }

    Some(StacAsset {
        key: key.to_owned(),
        title,
        href,
        media_type,
        roles,
        eo_bands,
        gsd,
        raster_bands,
    })
}

fn parse_raster_band_meta(val: &Value) -> Option<StacRasterBandMeta> {
    let obj = val.as_object()?;
    let nodata = obj
        .get("nodata")
        .or_else(|| obj.get("raster:nodata"))
        .and_then(|v| {
            v.as_f64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
        })
        .filter(|v| v.is_finite() || v.is_nan());
    Some(StacRasterBandMeta {
        scale: obj
            .get("scale")
            .or_else(|| obj.get("raster:scale"))
            .and_then(Value::as_f64),
        offset: obj
            .get("offset")
            .or_else(|| obj.get("raster:offset"))
            .and_then(Value::as_f64),
        nodata,
        unit: obj
            .get("unit")
            .or_else(|| obj.get("raster:unit"))
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

#[cfg(test)]
#[path = "parse_tests.rs"]
mod tests;
