//! Compact version-tagged JSON wire codec for [`CatalogTickPage`] cache
//! payloads (manual `serde_json` encoding without requiring `serde/derive` in
//! `veldmap-net`).

use serde_json::{Map, Value};

use super::types::{CatalogTickItem, CatalogTickPage};

/// Current wire version for cached [`CatalogTickPage`] JSON blobs.
const TICK_PAGE_WIRE_VERSION: u64 = 1;

/// Encode `page` as compact UTF-8 JSON bytes for [`super::CatalogCacheStore`].
pub(super) fn encode_tick_page(page: &CatalogTickPage) -> Result<Vec<u8>, serde_json::Error> {
    let mut items = Vec::with_capacity(page.items.len());
    for item in &page.items {
        let mut obj = Map::new();
        obj.insert("id".to_owned(), Value::String(item.id.clone()));
        if let Some(col) = &item.collection {
            obj.insert("collection".to_owned(), Value::String(col.clone()));
        }
        if let Some(dt) = &item.datetime {
            obj.insert("datetime".to_owned(), Value::String(dt.clone()));
        }
        if let Some(cc) = item.cloud_cover
            && cc.is_finite()
        {
            obj.insert("cloud_cover".to_owned(), Value::from(f64::from(cc)));
        }
        if let Some(platform) = &item.platform {
            obj.insert("platform".to_owned(), Value::String(platform.clone()));
        }
        if let Some(mgrs) = &item.mgrs_tile {
            obj.insert("mgrs_tile".to_owned(), Value::String(mgrs.clone()));
        }
        if let Some(level) = &item.processing_level {
            obj.insert("processing_level".to_owned(), Value::String(level.clone()));
        }
        if let Some(bbox) = item.bbox
            && bbox.iter().all(|v| v.is_finite())
        {
            obj.insert(
                "bbox".to_owned(),
                serde_json::json!([bbox[0], bbox[1], bbox[2], bbox[3]]),
            );
        }
        items.push(Value::Object(obj));
    }
    let root = serde_json::json!({
        "v": TICK_PAGE_WIRE_VERSION,
        "items": items,
    });
    serde_json::to_vec(&root)
}

/// Decode compact JSON bytes back into a [`CatalogTickPage`]. Returns `None` on
/// schema mismatch or malformed payloads so callers can safely treat corrupt
/// cache entries as misses.
pub(super) fn decode_tick_page(
    payload: &[u8],
    fetched_at_unix_secs: i64,
) -> Option<CatalogTickPage> {
    let val: Value = serde_json::from_slice(payload).ok()?;
    let obj = val.as_object()?;
    if obj.get("v").and_then(Value::as_u64)? != TICK_PAGE_WIRE_VERSION {
        return None;
    }
    let raw_items = obj.get("items").and_then(Value::as_array)?;
    let mut items = Vec::with_capacity(raw_items.len());
    for entry in raw_items {
        let item_obj = entry.as_object()?;
        let id = item_obj.get("id").and_then(Value::as_str)?.to_owned();
        let collection = item_obj
            .get("collection")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let datetime = item_obj
            .get("datetime")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let cloud_cover = item_obj
            .get("cloud_cover")
            .and_then(Value::as_f64)
            .map(|v| v as f32)
            .filter(|v| v.is_finite());
        let platform = item_obj
            .get("platform")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let mgrs_tile = item_obj
            .get("mgrs_tile")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let processing_level = item_obj
            .get("processing_level")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let bbox = item_obj
            .get("bbox")
            .and_then(Value::as_array)
            .and_then(|arr| {
                if arr.len() != 4 {
                    return None;
                }
                let coords = [
                    arr[0].as_f64()?,
                    arr[1].as_f64()?,
                    arr[2].as_f64()?,
                    arr[3].as_f64()?,
                ];
                coords.iter().all(|v| v.is_finite()).then_some(coords)
            });
        items.push(CatalogTickItem {
            id,
            collection,
            datetime,
            cloud_cover,
            platform,
            mgrs_tile,
            processing_level,
            bbox,
        });
    }
    Some(CatalogTickPage {
        items,
        fetched_at_unix_secs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tick_page_round_trips_and_rejects_unknown_version() {
        let page = CatalogTickPage {
            items: vec![CatalogTickItem {
                id: "S2A_32TLS_20250712_0_L2A".to_owned(),
                collection: Some("sentinel-2-l2a".to_owned()),
                datetime: Some("2025-07-12T10:20:31Z".to_owned()),
                cloud_cover: Some(4.5),
                platform: Some("sentinel-2a".to_owned()),
                mgrs_tile: Some("MGRS-32TLS".to_owned()),
                processing_level: Some("L2A (BOA)".to_owned()),
                bbox: Some([7.0, 46.0, 8.0, 47.0]),
            }],
            fetched_at_unix_secs: 1_752_315_600,
        };
        let encoded = encode_tick_page(&page).expect("encode");
        let decoded = decode_tick_page(&encoded, page.fetched_at_unix_secs).expect("decode");
        assert_eq!(decoded, page);

        assert!(decode_tick_page(br#"{"v":99,"items":[]}"#, 0).is_none());
        assert!(decode_tick_page(b"not-json", 0).is_none());
    }
}
