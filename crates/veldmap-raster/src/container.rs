//! Extensible [`FormatRegistry`] and multi-file [`DatasetContainer`] seam
//! yielding semantic [`BandMeta`] descriptors over single-file [`ByteSource`]
//! rasters and multi-object [`ObjectStore`] containers.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use veldmap_core::budget::MemoryBudget;
use veldmap_core::io::{ByteSource, ObjectStore};
use veldmap_core::sync::{CancelToken, lock_unpoisoned};
use veldmap_core::tile::{BandKey, SourceFingerprint};

use crate::RasterError;
use crate::adapters::{JpegSource, PngSource};
use crate::image_codec::{has_jpeg_magic, has_png_magic};
use crate::open::{OpenRasterOptions, OpenedRaster};
use crate::pipeline::{BandInfo, ExternalBandMeta, RasterSource};
use crate::sidecar::SidecarGeoref;
use crate::tiff::{TiffSource, has_tiff_magic};

/// Semantic metadata for one logical band or variable exposed by a
/// [`DatasetContainer`].
#[derive(Clone, Debug, PartialEq)]
pub struct BandMeta {
    /// Deterministic `Copy` cache key (`BandKey::Display`, `BandKey::Index`, or
    /// `BandKey::Named`).
    pub key: BandKey,
    /// Canonical band or variable name (persisted as raw `String` in JSON
    /// rather than hashing).
    pub name: String,
    /// Optional STAC EO common name (e.g., `"red"`, `"nir"`, `"swir16"`).
    pub common_name: Option<String>,
    /// Optional center wavelength in nanometres (e.g., `665.0` for S2 B04).
    pub wavelength_nm: Option<f32>,
    /// Optional semantic QA mask schema identifier (e.g., `"esa-s2-scl"`,
    /// `"landsat-qa-pixel"`).
    pub qa_schema: Option<String>,
}

impl BandMeta {
    /// Derive default [`BandMeta`] from a single-file raster's [`BandInfo`].
    pub fn from_band_info(info: &BandInfo) -> Self {
        let name = info
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| match info.band_key {
                BandKey::Display => "Display".to_owned(),
                BandKey::Index(i) => format!("Band {}", usize::from(i) + 1),
                BandKey::Named(h) => format!("Band {h:016x}"),
            });
        Self {
            key: info.band_key,
            name,
            common_name: None,
            wavelength_nm: None,
            qa_schema: None,
        }
    }
}

/// Unified single-file or multi-file raster dataset container yielding semantic
/// [`BandMeta`] descriptors and opening constituent [`RasterSource`] streams on
/// demand.
pub trait DatasetContainer: Send + Sync {
    /// Canonical format identifier (e.g. `"geotiff"`, `"png"`, `"jpeg"`,
    /// `"multi-file"`).
    fn format_id(&self) -> &'static str;

    /// All logical bands/variables exposed by this container in display order.
    fn bands(&self) -> &[BandMeta];

    /// Look up semantic metadata for `key`.
    fn band_meta(&self, key: BandKey) -> Option<&BandMeta> {
        self.bands().iter().find(|b| b.key == key)
    }

    /// Look up semantic metadata by canonical `name` (exact) or EO
    /// `common_name` (ASCII case-insensitive).
    fn find_band_by_name(&self, name: &str) -> Option<&BandMeta> {
        self.bands().iter().find(|b| {
            b.name == name
                || b.common_name
                    .as_deref()
                    .is_some_and(|c| c.eq_ignore_ascii_case(name))
        })
    }

    /// Open (or return a cached handle to) the [`RasterSource`] backing `band`.
    fn open_band(
        &self,
        band: BandKey,
        budget: &MemoryBudget,
        cancel: &CancelToken,
    ) -> Result<Arc<dyn RasterSource>, RasterError>;
}

/// [`DatasetContainer`] wrapping a single opened [`RasterSource`] (GeoTIFF/COG,
/// PNG, or JPEG).
pub struct SingleRasterContainer {
    format_id: &'static str,
    source: Arc<dyn RasterSource>,
    bands: Vec<BandMeta>,
}

impl SingleRasterContainer {
    /// Wrap `source` as a [`SingleRasterContainer`], deriving [`BandMeta`] from
    /// `source.description().bands`.
    pub fn new(format_id: &'static str, source: Arc<dyn RasterSource>) -> Self {
        let bands = source
            .description()
            .bands
            .iter()
            .map(BandMeta::from_band_info)
            .collect();
        Self {
            format_id,
            source,
            bands,
        }
    }

    /// Wrap `source` with caller-supplied semantic [`BandMeta`] descriptors.
    pub fn with_bands(
        format_id: &'static str,
        source: Arc<dyn RasterSource>,
        bands: Vec<BandMeta>,
    ) -> Self {
        Self {
            format_id,
            source,
            bands,
        }
    }

    /// Borrow the underlying [`RasterSource`].
    pub fn source(&self) -> &Arc<dyn RasterSource> {
        &self.source
    }
}

impl DatasetContainer for SingleRasterContainer {
    fn format_id(&self) -> &'static str {
        self.format_id
    }

    fn bands(&self) -> &[BandMeta] {
        &self.bands
    }

    fn open_band(
        &self,
        band: BandKey,
        _budget: &MemoryBudget,
        cancel: &CancelToken,
    ) -> Result<Arc<dyn RasterSource>, RasterError> {
        if cancel.is_cancelled() {
            return Err(RasterError::Cancelled);
        }
        if self.bands.iter().any(|b| b.key == band) {
            Ok(Arc::clone(&self.source))
        } else {
            Err(RasterError::Decode(format!(
                "band {band:?} is not present in {} container",
                self.format_id
            )))
        }
    }
}

/// Descriptor for one constituent file/object band inside an
/// [`ObjectStoreContainer`].
#[derive(Clone, Debug)]
pub struct ObjectStoreBandEntry {
    pub meta: BandMeta,
    pub object_key: String,
    pub fingerprint: SourceFingerprint,
    pub external_bands: Vec<ExternalBandMeta>,
}

/// Multi-file [`DatasetContainer`] backed by an [`ObjectStore`] and opened
/// lazily through a [`FormatRegistry`] (caching opened [`RasterSource`] handles
/// per [`BandKey`]).
pub struct ObjectStoreContainer {
    format_id: &'static str,
    store: Arc<dyn ObjectStore>,
    registry: Arc<FormatRegistry>,
    bands: Vec<BandMeta>,
    entries: HashMap<BandKey, ObjectStoreBandEntry>,
    opened: Mutex<HashMap<BandKey, Arc<dyn RasterSource>>>,
}

impl ObjectStoreContainer {
    /// Construct a multi-file container over `store` using `registry` to open
    /// constituent objects lazily on [`DatasetContainer::open_band`].
    pub fn new(
        format_id: &'static str,
        store: Arc<dyn ObjectStore>,
        registry: Arc<FormatRegistry>,
        band_entries: Vec<ObjectStoreBandEntry>,
    ) -> Self {
        let mut bands = Vec::with_capacity(band_entries.len());
        let mut entries = HashMap::with_capacity(band_entries.len());
        for entry in band_entries {
            bands.push(entry.meta.clone());
            entries.insert(entry.meta.key, entry);
        }
        Self {
            format_id,
            store,
            registry,
            bands,
            entries,
            opened: Mutex::new(HashMap::new()),
        }
    }

    /// Borrow the underlying [`ObjectStore`].
    pub fn store(&self) -> &Arc<dyn ObjectStore> {
        &self.store
    }

    /// Look up the relative object key backing `band`.
    pub fn object_key_for_band(&self, band: BandKey) -> Option<&str> {
        self.entries.get(&band).map(|e| e.object_key.as_str())
    }
}

impl DatasetContainer for ObjectStoreContainer {
    fn format_id(&self) -> &'static str {
        self.format_id
    }

    fn bands(&self) -> &[BandMeta] {
        &self.bands
    }

    fn open_band(
        &self,
        band: BandKey,
        budget: &MemoryBudget,
        cancel: &CancelToken,
    ) -> Result<Arc<dyn RasterSource>, RasterError> {
        if cancel.is_cancelled() {
            return Err(RasterError::Cancelled);
        }
        if let Some(cached) = lock_unpoisoned(&self.opened).get(&band).cloned() {
            return Ok(cached);
        }
        let entry = self.entries.get(&band).ok_or_else(|| {
            RasterError::Decode(format!(
                "band {band:?} is not present in {} container",
                self.format_id
            ))
        })?;
        let byte_source = self
            .store
            .open_byte_source(&entry.object_key, cancel)?
            .ok_or_else(|| {
                RasterError::Decode(format!(
                    "object '{}' for band '{}' not found in {} container",
                    entry.object_key, entry.meta.name, self.format_id
                ))
            })?;
        let opened = self.registry.open_byte_source(
            byte_source,
            entry.fingerprint,
            OpenRasterOptions {
                sidecars: None,
                external_bands: &entry.external_bands,
            },
            budget,
            cancel,
        )?;
        let mut cache = lock_unpoisoned(&self.opened);
        let shared = cache
            .entry(band)
            .or_insert_with(|| Arc::clone(&opened.source));
        Ok(Arc::clone(shared))
    }
}

/// Pluggable single-stream ([`ByteSource`]) format opener registered in
/// [`FormatRegistry`].
pub trait ByteFormatOpener: Send + Sync {
    /// Short stable format identifier (e.g., `"geotiff"`, `"png"`, `"jpeg"`).
    fn format_id(&self) -> &'static str;

    /// Return `true` if the leading magic bytes `head` match this format.
    fn matches_magic(&self, head: &[u8]) -> bool;

    /// Open `source` as a [`RasterSource`] applying `options`.
    fn open(
        &self,
        source: Arc<dyn ByteSource>,
        fingerprint: SourceFingerprint,
        options: OpenRasterOptions<'_>,
        budget: &MemoryBudget,
        cancel: &CancelToken,
    ) -> Result<OpenedRaster, RasterError>;
}

/// Pluggable multi-object ([`ObjectStore`]) container opener registered in
/// [`FormatRegistry`] (e.g., future EOPF Zarr or local Sentinel-2 `.SAFE`
/// openers).
pub trait StoreFormatOpener: Send + Sync {
    /// Short stable format identifier (e.g., `"eopf-zarr"`, `"s2-safe"`).
    fn format_id(&self) -> &'static str;

    /// Probe whether `store` matches this container format.
    fn probe_store(
        &self,
        store: &dyn ObjectStore,
        cancel: &CancelToken,
    ) -> Result<bool, RasterError>;

    /// Open `store` into a [`DatasetContainer`].
    fn open_store(
        &self,
        store: Arc<dyn ObjectStore>,
        registry: &Arc<FormatRegistry>,
        budget: &MemoryBudget,
        cancel: &CancelToken,
    ) -> Result<Arc<dyn DatasetContainer>, RasterError>;
}

struct TiffFormatOpener;

impl ByteFormatOpener for TiffFormatOpener {
    fn format_id(&self) -> &'static str {
        "geotiff"
    }

    fn matches_magic(&self, head: &[u8]) -> bool {
        has_tiff_magic(head)
    }

    fn open(
        &self,
        source: Arc<dyn ByteSource>,
        fingerprint: SourceFingerprint,
        options: OpenRasterOptions<'_>,
        budget: &MemoryBudget,
        cancel: &CancelToken,
    ) -> Result<OpenedRaster, RasterError> {
        let sidecar = options.sidecars.filter(|sc| !sc.is_empty()).cloned();
        let src = TiffSource::open_with_options(
            source,
            fingerprint,
            sidecar,
            options.external_bands,
            budget,
            cancel,
        )?;
        Ok(OpenedRaster {
            source: Arc::new(src),
            ignored_sidecar_error: None,
        })
    }
}

struct PngFormatOpener;

impl ByteFormatOpener for PngFormatOpener {
    fn format_id(&self) -> &'static str {
        "png"
    }

    fn matches_magic(&self, head: &[u8]) -> bool {
        has_png_magic(head)
    }

    fn open(
        &self,
        source: Arc<dyn ByteSource>,
        fingerprint: SourceFingerprint,
        options: OpenRasterOptions<'_>,
        budget: &MemoryBudget,
        cancel: &CancelToken,
    ) -> Result<OpenedRaster, RasterError> {
        let placement = options
            .sidecars
            .cloned()
            .and_then(SidecarGeoref::into_placement);
        let src = PngSource::open(source, fingerprint, placement, budget, cancel)?;
        Ok(OpenedRaster {
            source: Arc::new(src),
            ignored_sidecar_error: None,
        })
    }
}

struct JpegFormatOpener;

impl ByteFormatOpener for JpegFormatOpener {
    fn format_id(&self) -> &'static str {
        "jpeg"
    }

    fn matches_magic(&self, head: &[u8]) -> bool {
        has_jpeg_magic(head)
    }

    fn open(
        &self,
        source: Arc<dyn ByteSource>,
        fingerprint: SourceFingerprint,
        options: OpenRasterOptions<'_>,
        budget: &MemoryBudget,
        cancel: &CancelToken,
    ) -> Result<OpenedRaster, RasterError> {
        let placement = options
            .sidecars
            .cloned()
            .and_then(SidecarGeoref::into_placement);
        let src = JpegSource::open(source, fingerprint, placement, budget, cancel)?;
        Ok(OpenedRaster {
            source: Arc::new(src),
            ignored_sidecar_error: None,
        })
    }
}

/// Ordered registry of single-file [`ByteFormatOpener`]s and multi-file
/// [`StoreFormatOpener`]s.
#[derive(Default)]
pub struct FormatRegistry {
    byte_openers: Vec<Arc<dyn ByteFormatOpener>>,
    store_openers: Vec<Arc<dyn StoreFormatOpener>>,
}

impl FormatRegistry {
    /// Construct a registry pre-populated with VeldMap's built-in formats
    /// (`geotiff`, `png`, `jpeg`).
    pub fn builtin() -> Self {
        let mut reg = Self::default();
        reg.register_byte_format(Arc::new(TiffFormatOpener));
        reg.register_byte_format(Arc::new(PngFormatOpener));
        reg.register_byte_format(Arc::new(JpegFormatOpener));
        reg
    }

    /// Append a custom single-file [`ByteFormatOpener`].
    pub fn register_byte_format(&mut self, opener: Arc<dyn ByteFormatOpener>) {
        self.byte_openers.push(opener);
    }

    /// Append a custom multi-file [`StoreFormatOpener`].
    pub fn register_store_format(&mut self, opener: Arc<dyn StoreFormatOpener>) {
        self.store_openers.push(opener);
    }

    /// List registered single-file format identifiers in probe order.
    pub fn registered_byte_formats(&self) -> Vec<&'static str> {
        self.byte_openers.iter().map(|o| o.format_id()).collect()
    }

    /// List registered multi-file store format identifiers in probe order.
    pub fn registered_store_formats(&self) -> Vec<&'static str> {
        self.store_openers.iter().map(|o| o.format_id()).collect()
    }

    fn match_byte_opener(
        &self,
        source: &dyn ByteSource,
        cancel: &CancelToken,
    ) -> Result<&Arc<dyn ByteFormatOpener>, RasterError> {
        let mut head = [0u8; 16];
        let to_read = source.len().min(head.len() as u64) as usize;
        source.read_exact_at(0, &mut head[..to_read], cancel)?;
        self.byte_openers
            .iter()
            .find(|opener| opener.matches_magic(&head[..to_read]))
            .ok_or(RasterError::UnsupportedFormat)
    }

    /// Sniff `source` against registered [`ByteFormatOpener`]s and open its
    /// [`RasterSource`].
    pub fn open_byte_source(
        &self,
        source: Arc<dyn ByteSource>,
        fingerprint: SourceFingerprint,
        options: OpenRasterOptions<'_>,
        budget: &MemoryBudget,
        cancel: &CancelToken,
    ) -> Result<OpenedRaster, RasterError> {
        let opener = self.match_byte_opener(source.as_ref(), cancel)?;
        opener.open(source, fingerprint, options, budget, cancel)
    }

    /// Sniff `source` against registered [`ByteFormatOpener`]s and wrap the
    /// opened raster in a [`SingleRasterContainer`].
    pub fn open_container_from_bytes(
        &self,
        source: Arc<dyn ByteSource>,
        fingerprint: SourceFingerprint,
        options: OpenRasterOptions<'_>,
        budget: &MemoryBudget,
        cancel: &CancelToken,
    ) -> Result<Arc<dyn DatasetContainer>, RasterError> {
        let opener = self.match_byte_opener(source.as_ref(), cancel)?;
        let format_id = opener.format_id();
        let opened = opener.open(source, fingerprint, options, budget, cancel)?;
        Ok(Arc::new(SingleRasterContainer::new(
            format_id,
            opened.source,
        )))
    }

    /// Probe registered [`StoreFormatOpener`]s against `store` and open the
    /// first matching multi-file [`DatasetContainer`].
    pub fn open_container_from_store(
        self: &Arc<Self>,
        store: Arc<dyn ObjectStore>,
        budget: &MemoryBudget,
        cancel: &CancelToken,
    ) -> Result<Arc<dyn DatasetContainer>, RasterError> {
        for opener in &self.store_openers {
            if cancel.is_cancelled() {
                return Err(RasterError::Cancelled);
            }
            if opener.probe_store(store.as_ref(), cancel)? {
                return opener.open_store(store, self, budget, cancel);
            }
        }
        Err(RasterError::UnsupportedFormat)
    }
}

#[cfg(test)]
mod tests {
    use veldmap_core::io::testing::{MemoryByteSource, MemoryObjectStore};

    use super::*;
    use crate::image_codec::encode_png_rgba8;

    fn sample_png_bytes() -> Vec<u8> {
        let rgba = vec![255u8; 4 * 4 * 4];
        encode_png_rgba8(4, 4, &rgba).expect("encode png")
    }

    #[test]
    fn builtin_format_registry_opens_single_raster_container_with_band_meta() {
        let reg = FormatRegistry::builtin();
        assert_eq!(
            reg.registered_byte_formats(),
            vec!["geotiff", "png", "jpeg"]
        );

        let cancel = CancelToken::new();
        let budget = MemoryBudget::default();
        let src: Arc<dyn ByteSource> = Arc::new(MemoryByteSource::from_vec(sample_png_bytes()));
        let fp = SourceFingerprint::from_digest([1u8; 32]);

        let container = reg
            .open_container_from_bytes(src, fp, OpenRasterOptions::default(), &budget, &cancel)
            .expect("open png container");
        assert_eq!(container.format_id(), "png");
        assert_eq!(container.bands().len(), 1);
        assert_eq!(container.bands()[0].key, BandKey::Display);
        assert_eq!(container.bands()[0].name, "Display");
        let opened = container
            .open_band(BandKey::Display, &budget, &cancel)
            .expect("open display band");
        assert_eq!(opened.description().width, 4);
        assert!(
            container
                .open_band(BandKey::named("missing"), &budget, &cancel)
                .is_err()
        );
    }

    struct MockMultiFileOpener;

    impl StoreFormatOpener for MockMultiFileOpener {
        fn format_id(&self) -> &'static str {
            "mock-multispectral"
        }

        fn probe_store(
            &self,
            store: &dyn ObjectStore,
            cancel: &CancelToken,
        ) -> Result<bool, RasterError> {
            Ok(store.get("manifest.txt", 1024, cancel)?.is_some())
        }

        fn open_store(
            &self,
            store: Arc<dyn ObjectStore>,
            registry: &Arc<FormatRegistry>,
            _budget: &MemoryBudget,
            _cancel: &CancelToken,
        ) -> Result<Arc<dyn DatasetContainer>, RasterError> {
            let entries = vec![
                ObjectStoreBandEntry {
                    meta: BandMeta {
                        key: BandKey::named("B04"),
                        name: "B04".to_owned(),
                        common_name: Some("red".to_owned()),
                        wavelength_nm: Some(665.0),
                        qa_schema: None,
                    },
                    object_key: "bands/B04.png".to_owned(),
                    fingerprint: SourceFingerprint::from_digest([4u8; 32]),
                    external_bands: Vec::new(),
                },
                ObjectStoreBandEntry {
                    meta: BandMeta {
                        key: BandKey::named("SCL"),
                        name: "SCL".to_owned(),
                        common_name: Some("scl".to_owned()),
                        wavelength_nm: None,
                        qa_schema: Some("esa-s2-scl".to_owned()),
                    },
                    object_key: "bands/SCL.png".to_owned(),
                    fingerprint: SourceFingerprint::from_digest([9u8; 32]),
                    external_bands: Vec::new(),
                },
            ];
            Ok(Arc::new(ObjectStoreContainer::new(
                self.format_id(),
                store,
                Arc::clone(registry),
                entries,
            )))
        }
    }

    #[test]
    fn format_registry_opens_multi_file_object_store_container_with_semantic_band_meta() {
        let mut reg = FormatRegistry::builtin();
        reg.register_store_format(Arc::new(MockMultiFileOpener));
        let reg = Arc::new(reg);
        assert_eq!(reg.registered_store_formats(), vec!["mock-multispectral"]);

        let mut mem = MemoryObjectStore::new();
        mem.insert("manifest.txt", b"v1".to_vec());
        mem.insert("bands/B04.png", sample_png_bytes());
        mem.insert("bands/SCL.png", sample_png_bytes());
        let store: Arc<dyn ObjectStore> = Arc::new(mem);

        let cancel = CancelToken::new();
        let budget = MemoryBudget::default();
        let container = reg
            .open_container_from_store(store, &budget, &cancel)
            .expect("open multi-file container");
        assert_eq!(container.format_id(), "mock-multispectral");
        assert_eq!(container.bands().len(), 2);

        let red = container
            .find_band_by_name("RED")
            .expect("find by common_name");
        assert_eq!(red.key, BandKey::named("B04"));
        assert_eq!(red.wavelength_nm, Some(665.0));
        assert_eq!(red.qa_schema, None);

        let scl = container.find_band_by_name("SCL").expect("find by name");
        assert_eq!(scl.key, BandKey::named("SCL"));
        assert_eq!(scl.qa_schema.as_deref(), Some("esa-s2-scl"));

        let s1 = container
            .open_band(red.key, &budget, &cancel)
            .expect("open red");
        let s2 = container
            .open_band(red.key, &budget, &cancel)
            .expect("cached red");
        assert!(
            Arc::ptr_eq(&s1, &s2),
            "second open_band must reuse cached RasterSource"
        );
    }
}
