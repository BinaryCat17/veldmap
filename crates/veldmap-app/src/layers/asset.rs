//! Cohesive single-asset raster binding (`RasterAsset`), georeferencing/culling
//! (`GeoBinding`), stream wanted-set tracking (`LayerStream`), and origin
//! descriptors shared by `LayerKind::SingleRaster`, `LayerKind::BandMath`,
//! `LayerKind::Timeline`, `LayerKind::DemMosaic`, and `LayerKind::CatalogMosaic`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use veldmap_core::geo::{CullFrustum, FootprintBounds, Frame};
use veldmap_core::sync::lock_unpoisoned;
use veldmap_core::tile::{
    NodataOverride, OverlayCullTree, RASTER_TILE_SIZE, SourceId, StreamKey, TileKey, TileStreamSpec,
};
use veldmap_raster::{ExternalBandMeta, PyramidMeta, RasterSource};

use crate::gpu_tiles::tile_spec_bytes;

use super::CrsOverride;
use super::live_remote::LiveRemoteHandle;
use super::persist::{BandKeyWire, SavedBandAssetSource, SavedRemoteAssetRef};
use super::prefetch::RemotePrefetcher;

/// Authentication policy for opening a remote Cloud-Optimized GeoTIFF.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StacCogAuthMode {
    /// Zero-auth public scene (built-in sample scenes).
    None,
    /// Inherit auth mode & catalog origin from the STAC search that produced
    /// the displayed result list (decoupled from the live preset dropdown).
    FromSearchResult,
    /// Explicit user opt-in on a manually entered Direct COG URL.
    DirectCustom,
}

/// Cohesive georeferencing, CRS override, and frustum-culling state for one
/// [`RasterAsset`].
pub(super) struct GeoBinding {
    frame: Arc<Frame>,
    crs_override: Option<CrsOverride>,
    crs_override_epoch: u64,
    relaid: u64,
    cull: OverlayCullTree,
    source_pixel_size_m: Option<(f64, f64)>,
    footprint: Option<FootprintBounds>,
}

impl GeoBinding {
    pub(super) fn new(
        frame: Frame,
        width: u32,
        height: u32,
        max_level: u8,
        crs_override: Option<CrsOverride>,
        relaid: u64,
    ) -> Self {
        Self::from_arc(
            Arc::new(frame),
            width,
            height,
            max_level,
            crs_override,
            relaid,
        )
    }

    pub(super) fn from_arc(
        frame: Arc<Frame>,
        width: u32,
        height: u32,
        max_level: u8,
        crs_override: Option<CrsOverride>,
        relaid: u64,
    ) -> Self {
        let source_pixel_size_m = frame.pixel_size_m(width, height);
        let footprint = frame.footprint_bounds();
        let cull = OverlayCullTree::new(width, height, max_level);
        Self {
            frame,
            crs_override,
            crs_override_epoch: 0,
            relaid,
            cull,
            source_pixel_size_m,
            footprint,
        }
    }

    pub(super) fn frame(&self) -> &Arc<Frame> {
        &self.frame
    }

    pub(super) fn crs_override(&self) -> Option<&CrsOverride> {
        self.crs_override.as_ref()
    }

    pub(super) fn crs_override_epoch(&self) -> u64 {
        self.crs_override_epoch
    }

    pub(super) fn set_crs_override_epoch(&mut self, epoch: u64) {
        self.crs_override_epoch = epoch;
    }

    pub(super) fn relaid(&self) -> u64 {
        self.relaid
    }

    pub(super) fn source_pixel_size_m(&self) -> Option<(f64, f64)> {
        self.source_pixel_size_m
    }

    pub(super) fn footprint(&self) -> Option<FootprintBounds> {
        self.footprint
    }

    pub(super) fn intersects_frustum(&mut self, frustum: &CullFrustum) -> bool {
        self.cull.intersects_frustum(&self.frame, frustum)
    }

    pub(super) fn visible_cells(&mut self, level: u8, frustum: &CullFrustum) -> Vec<(u32, u32)> {
        self.cull.visible_cells(&self.frame, level, frustum)
    }

    pub(super) fn rebuild_cull(&mut self, width: u32, height: u32, max_level: u8) {
        self.cull = OverlayCullTree::new(width, height, max_level);
    }

    pub(super) fn apply_rebound_arc(
        &mut self,
        frame: Arc<Frame>,
        width: u32,
        height: u32,
        max_level: u8,
        crs_override: Option<CrsOverride>,
        relaid: u64,
    ) {
        self.source_pixel_size_m = frame.pixel_size_m(width, height);
        self.footprint = frame.footprint_bounds();
        self.frame = frame;
        self.crs_override = crs_override;
        self.crs_override_epoch = self.crs_override_epoch.saturating_add(1);
        self.relaid = relaid;
        self.rebuild_cull(width, height, max_level);
    }
}

/// One active tile stream inside a [`RasterAsset`].
pub(super) struct LayerStream {
    meta: PyramidMeta,
    wanted_shared: Arc<Mutex<HashSet<TileKey>>>,
    wanted: HashSet<TileKey>,
    observed_tile_bytes: usize,
}

impl LayerStream {
    pub(super) fn new(meta: PyramidMeta) -> Self {
        let initial_bytes = tile_spec_bytes(RASTER_TILE_SIZE, meta.spec);
        Self {
            meta,
            wanted_shared: Arc::new(Mutex::new(HashSet::new())),
            wanted: HashSet::new(),
            observed_tile_bytes: initial_bytes,
        }
    }

    pub(super) fn meta(&self) -> &PyramidMeta {
        &self.meta
    }

    pub(super) fn stream_key(&self) -> StreamKey {
        self.meta.stream_key()
    }

    pub(super) fn observed_tile_bytes(&self) -> usize {
        self.observed_tile_bytes
    }

    pub(super) fn observe_tile_bytes(&mut self, bytes: usize) {
        self.observed_tile_bytes = self.observed_tile_bytes.max(bytes);
    }

    pub(super) fn wanted(&self) -> &HashSet<TileKey> {
        &self.wanted
    }

    pub(super) fn wanted_shared(&self) -> Arc<Mutex<HashSet<TileKey>>> {
        Arc::clone(&self.wanted_shared)
    }

    pub(super) fn replace_wanted(&mut self, tiles: impl IntoIterator<Item = TileKey>) {
        self.wanted.clear();
        self.wanted.extend(tiles);
        lock_unpoisoned(&self.wanted_shared).clone_from(&self.wanted);
    }

    pub(super) fn clear_wanted(&mut self) {
        self.wanted.clear();
        lock_unpoisoned(&self.wanted_shared).clear();
    }
}

/// Sanitized metadata retained for a remote Cloud-Optimized GeoTIFF asset so
/// `session.json` and `.veldmap.json` can persist and reload remote layers and
/// STAC Band Math recipes without leaking query tokens or credentials.
#[derive(Clone, Debug)]
pub(super) struct RemoteAssetMeta {
    pub(super) canonical_url: String,
    pub(super) display_url: String,
    pub(super) auth_mode: StacCogAuthMode,
    pub(super) external_bands: Vec<ExternalBandMeta>,
    pub(super) stac_item_href: Option<String>,
    pub(super) asset_key: Option<String>,
    /// In-memory-only STAC item refresh policy retained for mid-scan `401`/`403`
    /// refresh on already-open remote layers; never persisted to disk.
    pub(super) refresh_policy: Option<super::StacItemRefreshPolicy>,
}

impl RemoteAssetMeta {
    pub(super) fn to_saved_ref(&self) -> SavedRemoteAssetRef {
        SavedRemoteAssetRef {
            url: self.canonical_url.clone(),
            auth_mode: Some(self.auth_mode),
            external_bands: self.external_bands.clone(),
            stac_item_href: self.stac_item_href.clone(),
            asset_key: self.asset_key.clone(),
        }
    }

    /// Build a [`super::RemoteCogSourceSpec`] carrying the retained in-memory
    /// refresh policy when all three refresh fields (`refresh_policy`,
    /// `stac_item_href`, `asset_key`) are present.
    pub(super) fn to_refresh_remote_spec(&self) -> Option<super::RemoteCogSourceSpec> {
        let refresh_policy = self.refresh_policy.clone()?;
        let stac_item_href = self.stac_item_href.clone()?;
        let asset_key = self.asset_key.clone()?;
        Some(super::RemoteCogSourceSpec {
            url: self.canonical_url.clone(),
            auth_mode: self.auth_mode,
            extra_headers: Vec::new(),
            external_bands: self.external_bands.clone(),
            stac_item_href: Some(stac_item_href),
            asset_key: Some(asset_key),
            refresh_policy: Some(refresh_policy),
        })
    }
}

/// Origin of a [`RasterAsset`]: either a local file on disk or a remote
/// asset backed by a shared interior-mutable [`LiveRemoteHandle`].
#[derive(Clone)]
pub(super) enum LayerOrigin {
    Local {
        path: PathBuf,
    },
    Remote {
        meta: RemoteAssetMeta,
        transport: LiveRemoteHandle,
    },
}

impl LayerOrigin {
    /// Construct a [`Self::Remote`] origin wrapping `(prefetcher, source)` in a
    /// shared [`LiveRemoteHandle`] with optional STAC `401`/`403` refresh
    /// metadata retained in memory.
    pub(super) fn remote(
        meta: RemoteAssetMeta,
        prefetcher: RemotePrefetcher,
        source: Arc<dyn RasterSource>,
    ) -> Self {
        let refresh_remote = meta.to_refresh_remote_spec();
        Self::Remote {
            meta,
            transport: LiveRemoteHandle::new(prefetcher, source, refresh_remote),
        }
    }
}

/// Cohesive raster asset bundling its backing [`RasterSource`], optional
/// [`RemotePrefetcher`], geodetic [`GeoBinding`], and active [`LayerStream`].
pub(super) struct RasterAsset {
    label: String,
    origin: LayerOrigin,
    source: Arc<dyn RasterSource>,
    fingerprint_hex: String,
    geo: GeoBinding,
    stream: LayerStream,
    nodata_override: NodataOverride,
}

/// Return whether `(scale, offset)` declares a non-identity affine scaling
/// (`scale != 1` or `offset != 0`).
pub(super) fn is_non_identity_affine(scale: f64, offset: f64) -> bool {
    (scale - 1.0).abs() > 1e-12 || offset.abs() > 1e-12
}

/// Return whether `info` declares a non-identity affine scaling (`scale != 1` or `offset != 0`).
pub(super) fn has_affine_scaling(info: &veldmap_raster::BandInfo) -> bool {
    is_non_identity_affine(info.scale, info.offset)
}

impl RasterAsset {
    pub(super) fn new(
        label: String,
        origin: LayerOrigin,
        source: Arc<dyn RasterSource>,
        geo: GeoBinding,
        meta: PyramidMeta,
    ) -> Self {
        let fingerprint_hex = source.fingerprint().to_hex();
        Self {
            label,
            origin,
            source,
            fingerprint_hex,
            geo,
            stream: LayerStream::new(meta),
            nodata_override: NodataOverride::Source,
        }
    }

    pub(super) fn with_nodata_override(mut self, nodata_override: NodataOverride) -> Self {
        self.nodata_override = nodata_override.sanitized();
        self
    }

    /// Build a sibling [`RasterAsset`] reusing this asset's backing source,
    /// origin, and geodetic [`Frame`] for a different [`TileStreamSpec`] (e.g.,
    /// extracting Band 4 NIR alongside Band 1 Red from a single local 4-band
    /// GeoTIFF for band math).
    pub(super) fn clone_for_stream(
        &self,
        label: String,
        spec: TileStreamSpec,
    ) -> Result<Self, String> {
        let meta = self.source.pyramid_meta(spec).map_err(|e| e.to_string())?;
        let desc = self.source.description();
        let geo = GeoBinding::from_arc(
            Arc::clone(self.geo.frame()),
            desc.width,
            desc.height,
            meta.max_level(),
            self.geo.crs_override().cloned(),
            self.geo.relaid(),
        );
        Ok(Self {
            label,
            origin: self.origin.clone(),
            source: Arc::clone(&self.source),
            fingerprint_hex: self.fingerprint_hex.clone(),
            geo,
            stream: LayerStream::new(meta),
            nodata_override: NodataOverride::Source,
        })
    }

    pub(super) fn label(&self) -> &str {
        &self.label
    }

    pub(super) fn origin(&self) -> &LayerOrigin {
        &self.origin
    }

    pub(super) fn local_path(&self) -> Option<&Path> {
        match &self.origin {
            LayerOrigin::Local { path } => Some(path.as_path()),
            LayerOrigin::Remote { .. } => None,
        }
    }

    pub(super) fn is_remote(&self) -> bool {
        matches!(self.origin, LayerOrigin::Remote { .. })
    }

    pub(super) fn remote_url(&self) -> Option<&str> {
        match &self.origin {
            LayerOrigin::Remote { meta, .. } => Some(meta.display_url.as_str()),
            LayerOrigin::Local { .. } => None,
        }
    }

    #[cfg(test)]
    pub(super) fn remote_prefetcher(&self) -> Option<RemotePrefetcher> {
        match &self.origin {
            LayerOrigin::Remote { transport, .. } => Some(transport.snapshot().prefetcher),
            LayerOrigin::Local { .. } => None,
        }
    }

    pub(super) fn live_remote(&self) -> Option<LiveRemoteHandle> {
        match &self.origin {
            LayerOrigin::Remote { transport, .. } => Some(transport.clone()),
            LayerOrigin::Local { .. } => None,
        }
    }

    /// Atomically snapshot `(source, remote_prefetcher)` from the same refresh
    /// generation (single `RwLock::read` for remote assets).
    pub(super) fn source_and_prefetcher(
        &self,
    ) -> (Arc<dyn RasterSource>, Option<RemotePrefetcher>) {
        match &self.origin {
            LayerOrigin::Local { .. } => (Arc::clone(&self.source), None),
            LayerOrigin::Remote { transport, .. } => {
                let snap = transport.snapshot();
                (snap.source, Some(snap.prefetcher))
            }
        }
    }

    pub(super) fn remote_meta(&self) -> Option<&RemoteAssetMeta> {
        match &self.origin {
            LayerOrigin::Remote { meta, .. } => Some(meta),
            LayerOrigin::Local { .. } => None,
        }
    }

    /// Snapshot this constituent band asset directly into a canonical
    /// [`SavedBandAssetSource`] for workspace persistence.
    pub(super) fn to_saved_band_asset(&self) -> SavedBandAssetSource {
        let band = self.stream.meta().spec.band;
        let band_name = matches!(band, veldmap_core::tile::BandKey::Named(_))
            .then(|| {
                self.source
                    .description()
                    .band_info(band)
                    .and_then(|info| info.name.clone())
            })
            .flatten();
        let band_wire = BandKeyWire::from_band(band, band_name.as_deref());
        match &self.origin {
            LayerOrigin::Local { path } => SavedBandAssetSource::Local {
                label: self.label.clone(),
                path: path.clone(),
                crs_override: self.geo.crs_override().cloned(),
                band: band_wire,
            },
            LayerOrigin::Remote { meta, .. } => SavedBandAssetSource::Remote {
                label: self.label.clone(),
                remote: meta.to_saved_ref(),
                band: band_wire,
            },
        }
    }

    /// Static raster metadata (immutable across `401`/`403` URL refreshes of
    /// the same canonical COG).
    pub(super) fn description(&self) -> &veldmap_raster::RasterDescription {
        self.source.description()
    }

    /// Clone the currently active [`RasterSource`] (reflecting any live
    /// `401`/`403` STAC URL refresh for remote assets).
    pub(super) fn source(&self) -> Arc<dyn RasterSource> {
        match &self.origin {
            LayerOrigin::Local { .. } => Arc::clone(&self.source),
            LayerOrigin::Remote { transport, .. } => transport.source(),
        }
    }

    pub(super) fn source_id(&self) -> SourceId {
        self.stream.meta().source
    }

    pub(super) fn fingerprint_hex(&self) -> &str {
        &self.fingerprint_hex
    }

    pub(super) fn geo(&self) -> &GeoBinding {
        &self.geo
    }

    pub(super) fn geo_mut(&mut self) -> &mut GeoBinding {
        &mut self.geo
    }

    pub(super) fn stream(&self) -> &LayerStream {
        &self.stream
    }

    pub(super) fn stream_mut(&mut self) -> &mut LayerStream {
        &mut self.stream
    }

    pub(super) fn meta(&self) -> &PyramidMeta {
        self.stream.meta()
    }

    pub(super) fn band_scale_offset(&self) -> (f64, f64) {
        self.source
            .description()
            .band_info(self.meta().spec.band)
            .map_or((1.0, 0.0), |b| (b.scale, b.offset))
    }

    /// Return whether this asset's active band is an unscaled 8-bit integer
    /// display band (`SampleType::U8` with identity scale/offset), indicating
    /// display-encoded sRGB input rather than physical linear reflectance.
    pub(super) fn is_unscaled_u8_srgb_band(&self) -> bool {
        self.source
            .description()
            .band_info(self.meta().spec.band)
            .is_some_and(|info| {
                !has_affine_scaling(info) && info.sample_type == veldmap_raster::SampleType::U8
            })
    }

    pub(super) fn band_units(&self) -> Option<String> {
        self.source
            .description()
            .band_info(self.meta().spec.band)
            .and_then(|b| b.units.clone())
    }

    pub(super) fn vertical_label(&self) -> Option<String> {
        self.source
            .description()
            .vertical_label_for_band(self.meta().spec.band)
    }

    /// Resolve the metres-per-vertical-unit scale factor for slope/hillshade
    /// gradients from GeoTIFF `VerticalUnitsGeoKey` (`4099`) /
    /// `VerticalCSTypeGeoKey` (`4096`), `GDAL_METADATA UNITTYPE`, or STAC
    /// `raster:bands[].unit` (falling back to `1.0` when unspecified).
    pub(super) fn vertical_to_metres(&self) -> f64 {
        resolve_vertical_to_metres(self.source.description(), self.meta().spec.band)
    }

    pub(super) fn nodata_override(&self) -> NodataOverride {
        self.nodata_override
    }

    /// Return the effective integer nodata value for this asset's active band
    /// after applying [`Self::nodata_override`], if finite, integral, and
    /// representable as `u32`.
    pub(super) fn categorical_nodata_value(&self) -> Option<u32> {
        let embedded = categorical_nodata_for_source(&*self.source, self.meta().spec.band);
        self.nodata_override.resolve_u32(embedded)
    }

    /// Return the active 16-bit unsigned nodata sentinel when this asset is
    /// streaming on the lossless scientific `R16Uint` optical track (`None`
    /// for `R32Float` or when nodata is absent/disabled).
    pub(super) fn scientific_nodata_u16(&self) -> Option<u16> {
        let spec = self.meta().spec;
        if !spec.is_scientific_u16() {
            return None;
        }
        self.source
            .description()
            .scientific_r16u_nodata(spec.band, self.nodata_override)
            .flatten()
    }

    pub(super) fn set_active_stream(&mut self, spec: TileStreamSpec) -> Result<bool, String> {
        let effective = if spec.is_scientific() && spec.gutter == 0 {
            veldmap_raster::preferred_scientific_stream_spec(
                self.source.description(),
                spec.band,
                self.nodata_override,
            )
        } else {
            veldmap_raster::stream_spec_for_band(spec.band, spec.format)
                .with_gutter(spec.gutter)
                .with_nodata_override(self.nodata_override)
        };
        if self.meta().spec == effective {
            return Ok(false);
        }
        let meta = self
            .source
            .pyramid_meta(effective)
            .map_err(|e| e.to_string())?;
        if self.meta().spec == meta.spec {
            return Ok(false);
        }
        let desc = self.source.description();
        self.geo
            .rebuild_cull(desc.width, desc.height, meta.max_level());
        self.stream = LayerStream::new(meta);
        Ok(true)
    }

    /// Apply a decode-time [`NodataOverride`] to this asset, returning
    /// `Ok(Some((source_id, superseded_spec)))` when `decode_rev` or format
    /// changed (including lossless `R16Uint` ↔ `R32Float` fallback when an
    /// override moves effective nodata outside `0..=65535`).
    ///
    /// Pass `is_relief = true` for Terrain Relief layers so even a `gutter = 0`
    /// fallback Relief stream strictly preserves `PixelFormat::R32Float`.
    pub(super) fn set_nodata_override(
        &mut self,
        nodata_override: NodataOverride,
        is_relief: bool,
    ) -> Result<Option<(SourceId, TileStreamSpec)>, String> {
        let sanitized = nodata_override.sanitized();
        let old_spec = self.meta().spec;
        let new_spec = if !is_relief && old_spec.is_scientific() && old_spec.gutter == 0 {
            veldmap_raster::preferred_scientific_stream_spec(
                self.source.description(),
                old_spec.band,
                sanitized,
            )
        } else {
            veldmap_raster::stream_spec_for_band(old_spec.band, old_spec.format)
                .with_gutter(old_spec.gutter)
                .with_nodata_override(sanitized)
        };
        if self.nodata_override == sanitized && old_spec == new_spec {
            return Ok(None);
        }
        let meta = self
            .source
            .pyramid_meta(new_spec)
            .map_err(|e| e.to_string())?;
        let desc = self.source.description();
        self.geo
            .rebuild_cull(desc.width, desc.height, meta.max_level());
        self.stream = LayerStream::new(meta);
        self.nodata_override = sanitized;
        Ok(Some((self.source_id(), old_spec)))
    }

    pub(super) fn apply_rebound_frame_arc(
        &mut self,
        frame: Arc<Frame>,
        crs_override: Option<CrsOverride>,
        relaid: u64,
    ) {
        let desc = self.source.description();
        let max_level = self.meta().max_level();
        self.geo.apply_rebound_arc(
            frame,
            desc.width,
            desc.height,
            max_level,
            crs_override,
            relaid,
        );
    }

    pub(super) fn appetite_weight_bytes(&self) -> u64 {
        (self.stream.observed_tile_bytes() as u64).max(1024)
    }

    pub(super) fn observed_tile_bytes(&self) -> usize {
        self.stream.observed_tile_bytes().max(1)
    }

    pub(super) fn observe_stream_tile_bytes(&mut self, stream: StreamKey, bytes: usize) -> bool {
        if self.stream.stream_key() == stream {
            self.stream.observe_tile_bytes(bytes);
            true
        } else {
            false
        }
    }

    pub(super) fn clear_wanted(&mut self) {
        self.stream.clear_wanted();
    }
}

/// Resolve the metres-per-vertical-unit scale factor for `(desc, band)` using
/// canonical precedence (explicit GeoKey `4099` > `GDAL_METADATA UNITTYPE` /
/// STAC `raster:bands[].unit` > inferred GeoKey `4096` default), falling back
/// to `1.0` when absent or unrecognized.
pub(super) fn resolve_vertical_to_metres(
    desc: &veldmap_raster::RasterDescription,
    band: veldmap_core::tile::BandKey,
) -> f64 {
    desc.vertical_unit_candidates_for_band(band)
        .into_iter()
        .flatten()
        .find_map(veldmap_core::tile::vertical_unit_to_metres)
        .unwrap_or(1.0)
}

/// Return the exact integer nodata value declared for `(source, band)` if
/// finite, integral (`fract() == 0.0`), and representable as `u32`.
pub(super) fn categorical_nodata_for_source(
    source: &dyn RasterSource,
    band: veldmap_core::tile::BandKey,
) -> Option<u32> {
    source
        .description()
        .band_info(band)
        .and_then(|b| b.nodata)
        .filter(|v| v.is_finite() && v.fract() == 0.0 && *v >= 0.0 && *v <= f64::from(u32::MAX))
        .map(|v| v as u32)
}
