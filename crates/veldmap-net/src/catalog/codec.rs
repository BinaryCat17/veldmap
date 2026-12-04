//! Compact version-tagged JSON wire codecs for [`CatalogTickPage`] and Tier-2
//! hydrated [`StacItem`] cache payloads.

use serde::{Deserialize, Serialize};

use crate::stac::{StacAsset, StacItem, StacRasterBandMeta};

use super::types::{CatalogTickItem, CatalogTickPage};

/// Current wire version for cached [`CatalogTickPage`] JSON blobs.
///
/// Bumped to `3` so warm v1/v2 Tier-1 pages cached prior to parsing
/// `s2:nodata_pixel_percentage` automatically invalidate and re-fetch on upgrade.
const TICK_PAGE_WIRE_VERSION: u64 = 3;

/// Current wire version for cached Tier-2 hydrated [`StacItem`] JSON blobs.
const HYDRATED_ITEM_WIRE_VERSION: u64 = 1;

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

#[derive(Serialize, Deserialize)]
struct RasterBandMetaWire {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scale: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    offset: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    nodata: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unit: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct StacAssetWire {
    key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    href: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    media_type: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    roles: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    eo_bands: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    gsd: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    raster_bands: Vec<RasterBandMetaWire>,
}

#[derive(Serialize, Deserialize)]
struct HydratedItemWire {
    v: u64,
    id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    collection: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    self_href: Option<String>,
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
    #[serde(default)]
    assets: Vec<StacAssetWire>,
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
    is_stale: bool,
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
        is_stale,
    })
}

/// Encode a Tier-2 hydrated [`StacItem`] as compact version-tagged JSON bytes
/// for `stac_items` persistence.
pub(super) fn encode_hydrated_item(item: &StacItem) -> Result<Vec<u8>, serde_json::Error> {
    let wire = HydratedItemWire {
        v: HYDRATED_ITEM_WIRE_VERSION,
        id: item.id.clone(),
        collection: item.collection.clone(),
        self_href: item.self_href.clone(),
        datetime: item.datetime.clone(),
        cloud_cover: item.cloud_cover.filter(|v| v.is_finite()),
        nodata_percentage: item.nodata_percentage.filter(|v| v.is_finite()),
        platform: item.platform.clone(),
        mgrs_tile: item.mgrs_tile.clone(),
        processing_level: item.processing_level.clone(),
        bbox: item.bbox.filter(|b| b.iter().all(|v| v.is_finite())),
        assets: item
            .assets
            .iter()
            .map(|a| StacAssetWire {
                key: a.key.clone(),
                title: a.title.clone(),
                href: a.href.clone(),
                media_type: a.media_type.clone(),
                roles: a.roles.clone(),
                eo_bands: a.eo_bands.clone(),
                gsd: a.gsd.filter(|v| v.is_finite()),
                raster_bands: a
                    .raster_bands
                    .iter()
                    .map(|rb| RasterBandMetaWire {
                        scale: rb.scale.filter(|v| v.is_finite()),
                        offset: rb.offset.filter(|v| v.is_finite()),
                        nodata: rb.nodata.filter(|v| v.is_finite()),
                        unit: rb.unit.clone(),
                    })
                    .collect(),
            })
            .collect(),
    };
    serde_json::to_vec(&wire)
}

/// Decode compact JSON bytes back into a Tier-2 hydrated [`StacItem`]. Returns
/// `None` on schema mismatch, malformed JSON, or empty item ID.
pub(super) fn decode_hydrated_item(payload: &[u8]) -> Option<StacItem> {
    let wire: HydratedItemWire = serde_json::from_slice(payload).ok()?;
    if wire.v != HYDRATED_ITEM_WIRE_VERSION || wire.id.trim().is_empty() {
        return None;
    }
    Some(StacItem {
        id: wire.id,
        collection: wire.collection,
        self_href: wire.self_href,
        datetime: wire.datetime,
        cloud_cover: wire.cloud_cover.filter(|v| v.is_finite()),
        nodata_percentage: wire.nodata_percentage.filter(|v| v.is_finite()),
        platform: wire.platform,
        mgrs_tile: wire.mgrs_tile,
        processing_level: wire.processing_level,
        bbox: wire.bbox.filter(|b| b.iter().all(|v| v.is_finite())),
        geometry: None,
        assets: wire
            .assets
            .into_iter()
            .map(|a| StacAsset {
                key: a.key,
                title: a.title,
                href: a.href,
                media_type: a.media_type,
                roles: a.roles,
                eo_bands: a.eo_bands,
                gsd: a.gsd.filter(|v| v.is_finite()),
                raster_bands: a
                    .raster_bands
                    .into_iter()
                    .map(|rb| StacRasterBandMeta {
                        scale: rb.scale.filter(|v| v.is_finite()),
                        offset: rb.offset.filter(|v| v.is_finite()),
                        nodata: rb.nodata.filter(|v| v.is_finite()),
                        unit: rb.unit,
                    })
                    .collect(),
            })
            .collect(),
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
            is_stale: false,
        };
        let encoded = encode_tick_page(&page).expect("encode");
        let raw_json: serde_json::Value = serde_json::from_slice(&encoded).expect("json");
        assert_eq!(raw_json["v"], serde_json::json!(TICK_PAGE_WIRE_VERSION));
        let decoded = decode_tick_page(&encoded, page.fetched_at_unix_secs, false).expect("decode");
        assert_eq!(decoded, page);
        let decoded_stale =
            decode_tick_page(&encoded, page.fetched_at_unix_secs, true).expect("decode stale");
        assert!(decoded_stale.is_stale);

        // Legacy v1/v2 cached pages (lacking `eo:cloud_cover` or `s2:nodata_pixel_percentage`)
        // must be rejected so they automatically re-fetch.
        assert!(
            decode_tick_page(
                br#"{"v":1,"items":[{"id":"S2A_32TLS_20250712_0_L2A","datetime":"2025-07-12T10:20:31Z"}]}"#,
                0,
                false,
            )
            .is_none()
        );
        assert!(
            decode_tick_page(
                br#"{"v":2,"items":[{"id":"S2A_32TLS_20250712_0_L2A","datetime":"2025-07-12T10:20:31Z","cloud_cover":4.5}]}"#,
                0,
                false,
            )
            .is_none()
        );
        assert!(decode_tick_page(br#"{"v":99,"items":[]}"#, 0, false).is_none());
        assert!(decode_tick_page(b"not-json", 0, false).is_none());
    }

    #[test]
    fn hydrated_stac_item_round_trips_assets_and_rejects_bad_version() {
        let item = StacItem {
            id: "S2A_32TLS_20250712_0_L2A".to_owned(),
            collection: Some("sentinel-2-l2a".to_owned()),
            self_href: None,
            datetime: Some("2025-07-12T10:20:31Z".to_owned()),
            cloud_cover: Some(3.25),
            nodata_percentage: Some(1.5),
            platform: Some("sentinel-2a".to_owned()),
            mgrs_tile: Some("MGRS-32TLS".to_owned()),
            processing_level: Some("L2A (BOA)".to_owned()),
            bbox: Some([7.0, 46.0, 8.0, 47.0]),
            geometry: None,
            assets: vec![StacAsset {
                key: "red".to_owned(),
                title: Some("Red (band 4) - 10m".to_owned()),
                href: "https://sentinel-cogs.s3.us-west-2.amazonaws.com/B04.tif".to_owned(),
                media_type: Some(
                    "image/tiff; application=geotiff; profile=cloud-optimized".to_owned(),
                ),
                roles: vec!["data".to_owned(), "reflectance".to_owned()],
                eo_bands: vec!["red".to_owned(), "B04".to_owned()],
                gsd: Some(10.0),
                raster_bands: vec![StacRasterBandMeta {
                    scale: Some(0.0001),
                    offset: Some(-0.1),
                    nodata: Some(0.0),
                    unit: None,
                }],
            }],
        };

        let encoded = encode_hydrated_item(&item).expect("encode hydrated");
        let decoded = decode_hydrated_item(&encoded).expect("decode hydrated");
        assert_eq!(decoded, item);

        assert!(decode_hydrated_item(br#"{"v":99,"id":"x","assets":[]}"#).is_none());
        assert!(decode_hydrated_item(br#"{"v":1,"id":"   ","assets":[]}"#).is_none());
        assert!(decode_hydrated_item(b"corrupt").is_none());
    }
}
