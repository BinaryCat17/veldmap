//! Compact version-tagged JSON wire codec for [`CatalogTickPage`] cache
//! payloads.

use serde::{Deserialize, Serialize};

use super::types::{CatalogTickItem, CatalogTickPage};

/// Current wire version for cached [`CatalogTickPage`] JSON blobs.
///
/// Bumped to `3` so warm v1/v2 Tier-1 pages cached prior to parsing
/// `s2:nodata_pixel_percentage` automatically invalidate and re-fetch on upgrade.
const TICK_PAGE_WIRE_VERSION: u64 = 3;

#[derive(Serialize, Deserialize)]
struct TickItemWire {
    id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    collection: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    datetime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cloud_cover: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    nodata_percentage: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    platform: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mgrs_tile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    processing_level: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bbox: Option<[f64; 4]>,
}

#[derive(Serialize, Deserialize)]
struct TickPageWire {
    v: u64,
    items: Vec<TickItemWire>,
}

/// Encode `page` as compact UTF-8 JSON bytes for [`super::CatalogCacheStore`].
pub(super) fn encode_tick_page(page: &CatalogTickPage) -> Result<Vec<u8>, serde_json::Error> {
    let wire = TickPageWire {
        v: TICK_PAGE_WIRE_VERSION,
        items: page
            .items
            .iter()
            .map(|item| TickItemWire {
                id: item.id.clone(),
                collection: item.collection.clone(),
                datetime: item.datetime.clone(),
                cloud_cover: item.cloud_cover.filter(|v| v.is_finite()),
                nodata_percentage: item.nodata_percentage.filter(|v| v.is_finite()),
                platform: item.platform.clone(),
                mgrs_tile: item.mgrs_tile.clone(),
                processing_level: item.processing_level.clone(),
                bbox: item.bbox.filter(|b| b.iter().all(|v| v.is_finite())),
            })
            .collect(),
    };
    serde_json::to_vec(&wire)
}

/// Decode compact JSON bytes back into a [`CatalogTickPage`]. Returns `None` on
/// schema mismatch or malformed payloads so callers can safely treat corrupt
/// cache entries as misses.
pub(super) fn decode_tick_page(
    payload: &[u8],
    fetched_at_unix_secs: i64,
) -> Option<CatalogTickPage> {
    let wire: TickPageWire = serde_json::from_slice(payload).ok()?;
    if wire.v != TICK_PAGE_WIRE_VERSION {
        return None;
    }
    let items = wire
        .items
        .into_iter()
        .map(|item| CatalogTickItem {
            id: item.id,
            collection: item.collection,
            datetime: item.datetime,
            cloud_cover: item.cloud_cover.filter(|v| v.is_finite()),
            nodata_percentage: item.nodata_percentage.filter(|v| v.is_finite()),
            platform: item.platform,
            mgrs_tile: item.mgrs_tile,
            processing_level: item.processing_level,
            bbox: item.bbox.filter(|b| b.iter().all(|v| v.is_finite())),
        })
        .collect();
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
                nodata_percentage: Some(12.25),
                platform: Some("sentinel-2a".to_owned()),
                mgrs_tile: Some("MGRS-32TLS".to_owned()),
                processing_level: Some("L2A (BOA)".to_owned()),
                bbox: Some([7.0, 46.0, 8.0, 47.0]),
            }],
            fetched_at_unix_secs: 1_752_315_600,
        };
        let encoded = encode_tick_page(&page).expect("encode");
        let raw_json: serde_json::Value = serde_json::from_slice(&encoded).expect("json");
        assert_eq!(raw_json["v"], serde_json::json!(TICK_PAGE_WIRE_VERSION));
        let decoded = decode_tick_page(&encoded, page.fetched_at_unix_secs).expect("decode");
        assert_eq!(decoded, page);

        // Legacy v1/v2 cached pages (lacking `eo:cloud_cover` or `s2:nodata_pixel_percentage`)
        // must be rejected so they automatically re-fetch.
        assert!(
            decode_tick_page(
                br#"{"v":1,"items":[{"id":"S2A_32TLS_20250712_0_L2A","datetime":"2025-07-12T10:20:31Z"}]}"#,
                0
            )
            .is_none()
        );
        assert!(
            decode_tick_page(
                br#"{"v":2,"items":[{"id":"S2A_32TLS_20250712_0_L2A","datetime":"2025-07-12T10:20:31Z","cloud_cover":4.5}]}"#,
                0
            )
            .is_none()
        );
        assert!(decode_tick_page(br#"{"v":99,"items":[]}"#, 0).is_none());
        assert!(decode_tick_page(b"not-json", 0).is_none());
    }
}
