//! Georeferenced raster overlay (`OverlayLayer`) with tagged [`LayerKind`]
//! (`SingleRaster` | `BandMath` | `Timeline` | `DemMosaic` | `CatalogMosaic`)
//! backed by cohesive [`RasterAsset`] units.

mod edits;
mod reload;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use veldmap_core::clock::SceneClock;
use veldmap_core::geo::{CullFrustum, FootprintBounds, Frame};
use veldmap_core::tile::{PixelFormat, SourceId, StreamKey, TileStreamSpec};
use veldmap_raster::{PyramidMeta, RasterSource};

use crate::clamp_opacity;
use crate::format::display_name_from_path;
use crate::render::ScratchDemand;
use crate::terrain::{ReliefBlendMode, ReliefMode};

use super::asset::{GeoBinding, LayerOrigin, LayerStream, RasterAsset, RemoteAssetMeta};
use super::band_math::{BandMathBand, BandMathLayerData, BandMathOperand, BandMathStyle};
use super::dem_mosaic::{
    DemMosaicLayerData, DemMosaicOpenRequest, MAX_DEM_MOSAIC_REGIONAL_EXIT_MPP,
};
use super::local_lens::{LocalLensSpec, LocalLensState};
use super::mosaic::{CatalogMosaicOpenRequest, CatalogTemporalMosaic, VISUAL_EXIT_MPP};
use super::prefetch::RemotePrefetcher;
#[cfg(test)]
use super::scene_content::SceneContent;
use super::style::{LayerStyle, LayerStyleSpec};
use super::timeline::{TimelineLayerData, TimelineOpenRequest};
use super::{CrsOverride, LayerId, LayerInitOptions};

use self::reload::ReloadState;

/// Iterator over every actively rendered or prefetched [`LayerStream`] owned
/// by an [`OverlayLayer`] (omitting a `BandMath` layer's QA mask stream while
/// masking is toggled off).
pub(super) enum ActiveStreams<'a> {
    Single(Option<&'a LayerStream>),
    Many(std::vec::IntoIter<&'a LayerStream>),
}

impl<'a> Iterator for ActiveStreams<'a> {
    type Item = &'a LayerStream;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Single(slot) => slot.take(),
            Self::Many(iter) => iter.next(),
        }
    }
}

/// Private initializer bundle unifying local and remote `SingleRaster`
/// construction without a long positional parameter list.
struct SingleLayerInit {
    id: LayerId,
    name: String,
    origin: LayerOrigin,
    source: Arc<dyn RasterSource>,
    frame: Frame,
    options: LayerInitOptions,
    relaid: u64,
}

/// Input parameters for constructing a remote Cloud-Optimized GeoTIFF
/// [`OverlayLayer`] via [`OverlayLayer::from_remote_source`].
pub(super) struct RemoteLayerSpec {
    pub(super) id: LayerId,
    pub(super) title: String,
    pub(super) meta: RemoteAssetMeta,
    pub(super) prefetcher: RemotePrefetcher,
    pub(super) source: Arc<dyn RasterSource>,
    pub(super) frame: Frame,
    pub(super) options: LayerInitOptions,
    pub(super) relaid: u64,
}

/// Tagged overlay kind distinguishing single-asset rasters, multi-asset GPU
/// band-math / RGB composites, multi-temporal timelines, static-grid DEM
/// mosaics (`COP-DEM`), and live catalog temporal mosaics (`Sentinel-2 L2A`).
pub(super) enum LayerKind {
    SingleRaster {
        asset: Box<RasterAsset>,
        style: LayerStyle,
        /// Optional reversible local multispectral lens sharing `asset`'s single
        /// `Arc<dyn RasterSource>` / `SourceId` / `GeoBinding` / `NodataOverride`.
        local_lens: Option<Box<LocalLensState>>,
        /// Persisted/user-assigned `▸ Raw Bands` role overrides retained even
        /// while `local_lens` is inactive (so generic-band GeoTIFFs can assign
        /// `Red`, `NIR`, etc. sequentially before activating a Lens).
        role_overrides: Vec<super::local_lens::LocalBandRoleOverride>,
    },
    BandMath(Box<BandMathLayerData>),
    Timeline(Box<TimelineLayerData>),
    DemMosaic(Box<DemMosaicLayerData>),
    CatalogMosaic(Box<CatalogTemporalMosaic>),
}

/// Georeferenced raster overlay inside [`super::stack::LayerStack`].
pub(super) struct OverlayLayer {
    id: LayerId,
    name: String,
    kind: LayerKind,
    /// Opt-in flag controlling whether this layer's root tiles stay pinned in
    /// `PendingUploads` (defaults `true` for local files; remote COGs,
    /// `DemMosaic`, and `Timeline` layers opt out).
    pin_root: bool,
    last_error: Option<String>,
    visible: bool,
    opacity: f32,
    reload: ReloadState,
}

/// Shared single-raster asset + style builder used by both
/// [`OverlayLayer::from_single_parts`] and `Timeline` single-epoch opens so
/// preferred stream spec, `PyramidMeta`, and `GeoBinding` stay strictly
/// consistent.
pub(super) struct SingleRasterPartsInput {
    pub(super) name: String,
    pub(super) origin: LayerOrigin,
    pub(super) source: Arc<dyn RasterSource>,
    pub(super) frame: Frame,
    pub(super) crs_override: Option<CrsOverride>,
    pub(super) style: Option<LayerStyleSpec>,
    pub(super) relaid: u64,
}

pub(super) fn build_single_raster_parts(
    input: SingleRasterPartsInput,
) -> (RasterAsset, LayerStyle) {
    let SingleRasterPartsInput {
        name,
        origin,
        source,
        frame,
        crs_override,
        style,
        relaid,
    } = input;
    let desc = source.description();
    let nodata_override = style
        .as_ref()
        .map_or(veldmap_core::tile::NodataOverride::Source, |s| {
            s.nodata_override.sanitized()
        });
    let preferred_spec = style
        .as_ref()
        .and_then(|s| s.resolve_stream_spec(desc))
        .unwrap_or_else(|| {
            let def = source.default_stream_spec();
            if def.is_scientific() && def.gutter == 0 {
                veldmap_raster::preferred_scientific_stream_spec(desc, def.band, nodata_override)
            } else {
                def.with_nodata_override(nodata_override)
            }
        });
    let fallback_spec = veldmap_raster::DISPLAY_STREAM_SPEC.with_nodata_override(nodata_override);
    let meta = source
        .pyramid_meta(preferred_spec)
        .or_else(|_| source.pyramid_meta(fallback_spec))
        .unwrap_or_else(|_| PyramidMeta {
            source: source.source_id(),
            spec: fallback_spec,
            levels: desc.levels.clone(),
        });
    let layer_style = LayerStyle::new(source.as_ref(), preferred_spec, meta.spec, style.as_ref());
    let geo = GeoBinding::new(
        frame,
        desc.width,
        desc.height,
        meta.max_level(),
        crs_override,
        relaid,
    );
    let asset =
        RasterAsset::new(name, origin, source, geo, meta).with_nodata_override(nodata_override);
    (asset, layer_style)
}

impl OverlayLayer {
    fn from_single_parts(init: SingleLayerInit) -> Self {
        let SingleLayerInit {
            id,
            name,
            origin,
            source,
            frame,
            options,
            relaid,
        } = init;
        let pin_root = matches!(origin, LayerOrigin::Local { .. });
        let local_lens_spec = options.local_lens;
        let (asset, style) = build_single_raster_parts(SingleRasterPartsInput {
            name: name.clone(),
            origin,
            source,
            frame,
            crs_override: options.crs_override,
            style: options.style,
            relaid,
        });
        let initial_role_overrides = local_lens_spec
            .as_deref()
            .map(|spec| {
                super::local_lens::sanitize_role_overrides(
                    asset.description(),
                    &spec.role_overrides,
                )
            })
            .unwrap_or_default();
        let local_lens = local_lens_spec.and_then(|spec| {
            if spec.recipe_id.trim().is_empty() {
                return None;
            }
            match LocalLensState::from_asset(&asset, *spec) {
                Ok(lens) => Some(Box::new(lens)),
                Err(err) => {
                    tracing::warn!(
                        layer_id = id.0,
                        error = %err,
                        "Saved local lens no longer matches raster bands; falling back to raw single-raster view"
                    );
                    None
                }
            }
        });
        let role_overrides = local_lens
            .as_deref()
            .map_or(initial_role_overrides, |lens| {
                lens.role_overrides().to_vec()
            });

        Self {
            id,
            name,
            kind: LayerKind::SingleRaster {
                asset: Box::new(asset),
                style,
                local_lens,
                role_overrides,
            },
            pin_root,
            last_error: None,
            visible: options.visible,
            opacity: clamp_opacity(options.opacity),
            reload: ReloadState::default(),
        }
    }

    pub(super) fn from_source(
        id: LayerId,
        path: PathBuf,
        source: Arc<dyn RasterSource>,
        frame: Frame,
        options: LayerInitOptions,
        relaid: u64,
    ) -> Self {
        let name = display_name_from_path(&path);
        Self::from_single_parts(SingleLayerInit {
            id,
            name,
            origin: LayerOrigin::Local { path },
            source,
            frame,
            options,
            relaid,
        })
    }

    /// Construct a remote Cloud-Optimized GeoTIFF overlay layer. Remote layers
    /// do not pin root tiles in `PendingUploads` (`pin_root = false`) and carry
    /// their [`RemotePrefetcher`] for asynchronous pinned prefetching.
    pub(super) fn from_remote_source(spec: RemoteLayerSpec) -> Self {
        let name = if spec.title.trim().is_empty() {
            spec.meta.canonical_url.clone()
        } else {
            spec.title
        };
        let origin = LayerOrigin::remote(spec.meta, spec.prefetcher, Arc::clone(&spec.source));
        Self::from_single_parts(SingleLayerInit {
            id: spec.id,
            name,
            origin,
            source: spec.source,
            frame: spec.frame,
            options: spec.options,
            relaid: spec.relaid,
        })
    }

    /// Construct a multi-asset GPU Band Math / RGB Composite overlay layer
    /// from concrete [`RasterAsset`] bands.
    #[cfg(test)]
    pub(super) fn from_band_math(
        id: LayerId,
        name: String,
        bands: Vec<RasterAsset>,
        qa: Option<RasterAsset>,
        style: BandMathStyle,
        visible: bool,
        opacity: f32,
    ) -> Self {
        debug_assert!(!bands.is_empty());
        let data = BandMathLayerData::from_assets(bands, qa, style);
        Self::from_band_math_data(id, name, data, visible, opacity)
    }

    /// Construct a multi-asset GPU Band Math overlay layer from generalized
    /// [`BandMathBand`] operands (including virtual `DemMosaic` operands for
    /// Forestry `CHM = Local DSM - Global COP-DEM`).
    pub(super) fn from_band_math_operands(
        id: LayerId,
        name: String,
        bands: Vec<BandMathBand>,
        qa: Option<RasterAsset>,
        style: BandMathStyle,
        visible: bool,
        opacity: f32,
    ) -> Self {
        debug_assert!(!bands.is_empty());
        let data = BandMathLayerData::new(bands, qa, style);
        Self::from_band_math_data(id, name, data, visible, opacity)
    }

    fn from_band_math_data(
        id: LayerId,
        name: String,
        data: BandMathLayerData,
        visible: bool,
        opacity: f32,
    ) -> Self {
        let any_remote =
            data.has_dem_mosaic_operand() || data.assets().into_iter().any(RasterAsset::is_remote);
        Self {
            id,
            name,
            kind: LayerKind::BandMath(Box::new(data)),
            pin_root: !any_remote,
            last_error: None,
            visible,
            opacity: clamp_opacity(opacity),
            reload: ReloadState::default(),
        }
    }

    /// Construct a multi-temporal `Timeline` overlay layer (`pin_root = false`).
    pub(super) fn from_timeline(id: LayerId, req: TimelineOpenRequest) -> Self {
        let name = if req.title.trim().is_empty() {
            "Timeline".to_owned()
        } else {
            req.title.trim().to_owned()
        };
        let visible = req.visible;
        let opacity = clamp_opacity(req.opacity);
        let data = TimelineLayerData::from_request(req);
        Self {
            id,
            name,
            kind: LayerKind::Timeline(Box::new(data)),
            pin_root: false,
            last_error: None,
            visible,
            opacity,
            reload: ReloadState::default(),
        }
    }

    /// Construct a global virtual DEM mosaic overlay layer (`pin_root = false`,
    /// single-logical-pyramid VRAM appetite).
    pub(super) fn from_dem_mosaic(id: LayerId, req: DemMosaicOpenRequest) -> Self {
        let name = req
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(|| req.preset.default_title().to_owned(), str::to_owned);
        let visible = req.visible;
        let opacity = clamp_opacity(req.opacity);
        let data = DemMosaicLayerData::from_request(req);
        Self {
            id,
            name,
            kind: LayerKind::DemMosaic(Box::new(data)),
            pin_root: false,
            last_error: None,
            visible,
            opacity,
            reload: ReloadState::default(),
        }
    }

    /// Construct a live catalog-backed Sentinel-2 L2A dynamic scene mosaic
    /// layer (`pin_root = false`, band-scaled logical pyramid VRAM appetite,
    /// zero auto-`BandStats` scans).
    pub(super) fn from_catalog_mosaic(
        id: LayerId,
        req: CatalogMosaicOpenRequest,
        clock: SceneClock,
    ) -> Self {
        let name = if req.title.trim().is_empty() {
            "Sentinel-2 L2A Live Mosaic".to_owned()
        } else {
            req.title.trim().to_owned()
        };
        let visible = req.visible;
        let opacity = clamp_opacity(req.opacity);
        let data = CatalogTemporalMosaic::from_request(req, clock);
        Self {
            id,
            name,
            kind: LayerKind::CatalogMosaic(Box::new(data)),
            pin_root: false,
            last_error: None,
            visible,
            opacity,
            reload: ReloadState::default(),
        }
    }

    pub(super) fn id(&self) -> LayerId {
        self.id
    }

    pub(super) fn name(&self) -> &str {
        &self.name
    }

    pub(in crate::layers) fn supports_slope_metric(&self) -> bool {
        match &self.kind {
            LayerKind::DemMosaic(_) => true,
            LayerKind::SingleRaster {
                asset, local_lens, ..
            } => local_lens.is_none() && asset.source().description().data_bands().next().is_some(),
            LayerKind::BandMath(_) | LayerKind::CatalogMosaic(_) => false,
            LayerKind::Timeline(tl) => tl.band_math_style().is_none(),
        }
    }

    pub(super) fn kind(&self) -> &LayerKind {
        &self.kind
    }

    pub(super) fn kind_mut(&mut self) -> &mut LayerKind {
        &mut self.kind
    }

    pub(super) fn single_asset(&self) -> Option<&RasterAsset> {
        match &self.kind {
            LayerKind::SingleRaster { asset, .. } => Some(asset),
            LayerKind::BandMath(_)
            | LayerKind::Timeline(_)
            | LayerKind::DemMosaic(_)
            | LayerKind::CatalogMosaic(_) => None,
        }
    }

    pub(super) fn has_active_local_lens(&self) -> bool {
        matches!(
            &self.kind,
            LayerKind::SingleRaster {
                local_lens: Some(_),
                ..
            }
        )
    }

    pub(super) fn saved_local_lens(&self) -> Option<LocalLensSpec> {
        match &self.kind {
            LayerKind::SingleRaster {
                local_lens,
                role_overrides,
                ..
            } => match local_lens.as_deref() {
                Some(lens) => Some(lens.to_spec()),
                None if !role_overrides.is_empty() => Some(LocalLensSpec {
                    recipe_id: String::new(),
                    role_overrides: role_overrides.clone(),
                    style: None,
                }),
                None => None,
            },
            LayerKind::BandMath(_)
            | LayerKind::Timeline(_)
            | LayerKind::DemMosaic(_)
            | LayerKind::CatalogMosaic(_) => None,
        }
    }

    /// Return `true` if this layer acts as an independent Terrain Drape
    /// modifier (pinned strictly above optical/analytical Lenses in
    /// `DrawSnapshot` assembly and excluded from auto-swipe selection).
    pub(super) fn is_terrain_drape(&self) -> bool {
        match &self.kind {
            LayerKind::DemMosaic(dm) => dm.is_terrain_drape(),
            LayerKind::SingleRaster { .. }
            | LayerKind::BandMath(_)
            | LayerKind::Timeline(_)
            | LayerKind::CatalogMosaic(_) => false,
        }
    }

    /// Return `true` if this active layer is currently rendering translucent
    /// `Hillshade + Multiply` terrain relief drape (so hover probes and source
    /// GSD fall through to the underlying optical/analytical Lens while
    /// Click-to-Inspect reports both).
    pub(super) fn is_multiply_hillshade(&self) -> bool {
        match &self.kind {
            LayerKind::DemMosaic(dm) => {
                dm.style().mode() == ReliefMode::Hillshade
                    && dm.style().blend_mode() == ReliefBlendMode::Multiply
            }
            LayerKind::SingleRaster {
                asset,
                style,
                local_lens,
                ..
            } => {
                local_lens.is_none()
                    && style.is_relief()
                    && asset.meta().spec.format == PixelFormat::R32Float
                    && style.relief().mode() == ReliefMode::Hillshade
                    && style.relief().blend_mode() == ReliefBlendMode::Multiply
            }
            LayerKind::BandMath(_) | LayerKind::Timeline(_) | LayerKind::CatalogMosaic(_) => false,
        }
    }

    /// Return the local disk reload target `(path, asset)` for reloadable
    /// single-raster local layers, or `None` for remote / multi-asset layers.
    pub(super) fn reload_target(&self) -> Option<(&Path, &RasterAsset)> {
        let asset = self.single_asset()?;
        let path = asset.local_path()?;
        Some((path, asset))
    }

    pub(super) fn is_remote(&self) -> bool {
        match &self.kind {
            LayerKind::SingleRaster { asset, .. } => asset.is_remote(),
            LayerKind::BandMath(bm) => {
                bm.has_dem_mosaic_operand() || bm.assets().into_iter().any(RasterAsset::is_remote)
            }
            LayerKind::Timeline(tl) => tl.is_remote(),
            LayerKind::DemMosaic(_) | LayerKind::CatalogMosaic(_) => true,
        }
    }

    pub(super) fn remote_url(&self) -> Option<&str> {
        match &self.kind {
            LayerKind::SingleRaster { asset, .. } => asset.remote_url(),
            LayerKind::BandMath(bm) => bm.assets().into_iter().find_map(RasterAsset::remote_url),
            LayerKind::Timeline(tl) => tl.remote_url(),
            LayerKind::DemMosaic(dm) => Some(dm.base_url()),
            LayerKind::CatalogMosaic(_) => None,
        }
    }

    /// Collect all distinct [`SourceId`]s referenced by this layer.
    pub(super) fn all_source_ids(&self) -> Vec<SourceId> {
        let mut out = Vec::new();
        match &self.kind {
            LayerKind::SingleRaster { asset, .. } => out.push(asset.source_id()),
            LayerKind::BandMath(bm) => {
                for b in &bm.bands {
                    match &b.operand {
                        BandMathOperand::Asset(a) => {
                            let src = a.source_id();
                            if !out.contains(&src) {
                                out.push(src);
                            }
                        }
                        BandMathOperand::DemMosaic(d) => {
                            for src in d.all_source_ids() {
                                if !out.contains(&src) {
                                    out.push(src);
                                }
                            }
                        }
                    }
                }
                if let Some(qa) = &bm.qa {
                    let src = qa.source_id();
                    if !out.contains(&src) {
                        out.push(src);
                    }
                }
            }
            LayerKind::Timeline(tl) => out = tl.all_source_ids(),
            LayerKind::DemMosaic(dm) => out = dm.all_source_ids(),
            LayerKind::CatalogMosaic(cm) => out = cm.all_source_ids(),
        }
        out
    }

    pub(super) fn has_source(&self, source_id: SourceId) -> bool {
        match &self.kind {
            LayerKind::SingleRaster { asset, .. } => asset.source_id() == source_id,
            LayerKind::BandMath(bm) => {
                bm.bands.iter().any(|b| match &b.operand {
                    BandMathOperand::Asset(a) => a.source_id() == source_id,
                    BandMathOperand::DemMosaic(d) => d.has_source(source_id),
                }) || bm.qa.as_ref().is_some_and(|q| q.source_id() == source_id)
            }
            LayerKind::Timeline(tl) => tl.has_source(source_id),
            LayerKind::DemMosaic(dm) => dm.has_source(source_id),
            LayerKind::CatalogMosaic(cm) => cm.has_source(source_id),
        }
    }

    pub(super) fn has_remote_source(&self, source_id: SourceId) -> bool {
        match &self.kind {
            LayerKind::SingleRaster { asset, .. } => {
                asset.source_id() == source_id && asset.source().is_remote()
            }
            LayerKind::BandMath(bm) => {
                bm.bands.iter().any(|b| match &b.operand {
                    BandMathOperand::Asset(a) => {
                        a.source_id() == source_id && a.source().is_remote()
                    }
                    BandMathOperand::DemMosaic(d) => d.has_source(source_id),
                }) || bm
                    .qa
                    .as_ref()
                    .is_some_and(|q| q.source_id() == source_id && q.source().is_remote())
            }
            LayerKind::Timeline(tl) => tl.has_remote_source(source_id),
            LayerKind::DemMosaic(dm) => dm.has_source(source_id),
            LayerKind::CatalogMosaic(cm) => cm.has_source(source_id),
        }
    }

    /// Iterate over every actively rendered or prefetched [`LayerStream`] owned
    /// by this layer (omitting a `BandMath` layer's QA stream while masking is
    /// toggled off).
    pub(super) fn streams(&self) -> ActiveStreams<'_> {
        match &self.kind {
            LayerKind::SingleRaster {
                asset, local_lens, ..
            } => match local_lens.as_deref() {
                Some(lens) => {
                    let out: Vec<_> = lens.band_assets().iter().map(RasterAsset::stream).collect();
                    ActiveStreams::Many(out.into_iter())
                }
                None => ActiveStreams::Single(Some(asset.stream())),
            },
            LayerKind::BandMath(bm) => {
                let mut out = Vec::with_capacity(bm.bands.len() + 1);
                for b in &bm.bands {
                    match &b.operand {
                        BandMathOperand::Asset(a) => out.push(a.stream()),
                        BandMathOperand::DemMosaic(d) => out.extend(d.active_streams()),
                    }
                }
                if bm.style.qa_mask_enabled()
                    && let Some(qa) = &bm.qa
                {
                    out.push(qa.stream());
                }
                ActiveStreams::Many(out.into_iter())
            }
            LayerKind::Timeline(tl) => ActiveStreams::Many(tl.active_streams().into_iter()),
            LayerKind::DemMosaic(dm) => ActiveStreams::Many(dm.active_streams().into_iter()),
            LayerKind::CatalogMosaic(cm) => ActiveStreams::Many(cm.active_streams().into_iter()),
        }
    }

    /// Number of active/prefetched streams yielded by [`Self::streams`].
    pub(super) fn active_stream_count(&self) -> usize {
        match &self.kind {
            LayerKind::SingleRaster { local_lens, .. } => local_lens
                .as_deref()
                .map_or(1, |lens| lens.band_assets().len()),
            LayerKind::BandMath(bm) => bm.active_stream_count(),
            LayerKind::Timeline(tl) => tl.active_stream_count(),
            LayerKind::DemMosaic(dm) => dm.active_stream_count(),
            LayerKind::CatalogMosaic(cm) => cm.active_stream_count(),
        }
    }

    /// Collect every [`StreamKey`] owned by this layer (including disabled QA,
    /// inactive open timeline epochs, and historically opened mosaic scenes),
    /// used for cancelling orphaned jobs when hiding or removing.
    pub(super) fn all_stream_keys(&self) -> Vec<StreamKey> {
        match &self.kind {
            LayerKind::SingleRaster {
                asset, local_lens, ..
            } => {
                let mut keys = vec![asset.meta().stream_key()];
                if let Some(lens) = local_lens.as_deref() {
                    for b in lens.band_assets() {
                        let k = b.meta().stream_key();
                        if !keys.contains(&k) {
                            keys.push(k);
                        }
                    }
                }
                keys
            }
            LayerKind::BandMath(bm) => {
                let mut keys = Vec::with_capacity(bm.bands.len() + usize::from(bm.qa.is_some()));
                for b in &bm.bands {
                    match &b.operand {
                        BandMathOperand::Asset(a) => {
                            let key = a.meta().stream_key();
                            if !keys.contains(&key) {
                                keys.push(key);
                            }
                        }
                        BandMathOperand::DemMosaic(d) => {
                            for key in d.all_stream_keys() {
                                if !keys.contains(&key) {
                                    keys.push(key);
                                }
                            }
                        }
                    }
                }
                if let Some(qa) = &bm.qa {
                    let key = qa.meta().stream_key();
                    if !keys.contains(&key) {
                        keys.push(key);
                    }
                }
                keys
            }
            LayerKind::Timeline(tl) => tl.all_stream_keys(),
            LayerKind::DemMosaic(dm) => dm.all_stream_keys(),
            LayerKind::CatalogMosaic(cm) => cm.all_stream_keys(),
        }
    }

    /// Collect active `(SourceId, TileStreamSpec)` pairs (preserving
    /// `decode_rev`) owned by this layer so hiding, removing, or reloading a
    /// shared-source layer can cancel and prune orphaned revisions.
    pub(super) fn active_stream_specs(&self) -> Vec<(SourceId, TileStreamSpec)> {
        let mut out = Vec::new();
        for s in self.streams() {
            let pair = (s.meta().source, s.meta().spec);
            if !out.contains(&pair) {
                out.push(pair);
            }
        }
        out
    }

    pub(super) fn is_visible(&self) -> bool {
        self.visible
    }

    pub(super) fn opacity(&self) -> f32 {
        self.opacity
    }

    pub(super) fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    pub(super) fn pin_root(&self) -> bool {
        self.pin_root
    }

    /// Return the shared viewport [`ScratchDemand`] required when this layer is
    /// active.
    pub(super) fn scratch_requirements(&self) -> ScratchDemand {
        if !self.is_active() {
            return ScratchDemand::NONE;
        }
        match &self.kind {
            LayerKind::SingleRaster { local_lens, .. } => match local_lens.as_deref() {
                Some(lens) => ScratchDemand::band_math(lens.band_assets().len(), false, false),
                None => ScratchDemand::NONE,
            },
            LayerKind::BandMath(bm) => bm.scratch_requirements(),
            LayerKind::Timeline(tl) => tl.scratch_requirements(),
            LayerKind::DemMosaic(dm) => dm.scratch_requirements(),
            LayerKind::CatalogMosaic(cm) => cm.scratch_requirements(),
        }
    }

    pub(super) fn observe_stream_tile_bytes(&mut self, stream: StreamKey, bytes: usize) {
        match &mut self.kind {
            LayerKind::SingleRaster {
                asset, local_lens, ..
            } => {
                let _ = asset.observe_stream_tile_bytes(stream, bytes);
                if let Some(lens) = local_lens.as_deref_mut() {
                    for b in lens.band_assets_mut() {
                        let _ = b.observe_stream_tile_bytes(stream, bytes);
                    }
                }
            }
            LayerKind::BandMath(bm) => {
                for a in bm.all_assets_mut() {
                    let _ = a.observe_stream_tile_bytes(stream, bytes);
                }
            }
            LayerKind::Timeline(tl) => tl.observe_stream_tile_bytes(stream, bytes),
            LayerKind::DemMosaic(dm) => dm.observe_stream_tile_bytes(stream, bytes),
            LayerKind::CatalogMosaic(cm) => cm.observe_stream_tile_bytes(stream, bytes),
        }
    }

    pub(super) fn footprint(&self) -> Option<FootprintBounds> {
        match &self.kind {
            LayerKind::SingleRaster { asset, .. } => asset.geo().footprint(),
            LayerKind::BandMath(bm) => bm.footprint(),
            LayerKind::Timeline(tl) => tl.footprint(),
            LayerKind::DemMosaic(_) | LayerKind::CatalogMosaic(_) => None,
        }
    }

    pub(super) fn source_pixel_size_m(&self) -> Option<(f64, f64)> {
        match &self.kind {
            LayerKind::SingleRaster { asset, .. } => asset.geo().source_pixel_size_m(),
            LayerKind::BandMath(bm) => bm.source_pixel_size_m(),
            LayerKind::Timeline(tl) => tl.source_pixel_size_m(),
            LayerKind::DemMosaic(dm) => dm.source_pixel_size_m(),
            LayerKind::CatalogMosaic(cm) => cm.source_pixel_size_m(),
        }
    }

    /// Return whether any actively rendered asset of this layer intersects the
    /// camera `frustum` (O(1) coarsest-level bounding sphere check, or current
    /// `viewport_mpp` within mosaic cutoff).
    pub(super) fn intersects_frustum(&mut self, frustum: &CullFrustum, viewport_mpp: f64) -> bool {
        if !self.is_active() {
            return false;
        }
        match &mut self.kind {
            LayerKind::SingleRaster { asset, .. } => asset.geo_mut().intersects_frustum(frustum),
            LayerKind::BandMath(bm) => bm.intersects_frustum(frustum),
            LayerKind::Timeline(tl) => {
                for idx in tl.render_epoch_indices().into_iter().flatten() {
                    if let Some(content) = tl.epoch_content_mut(idx)
                        && content.intersects_frustum(frustum)
                    {
                        return true;
                    }
                }
                false
            }
            LayerKind::DemMosaic(dm) => {
                !dm.too_coarse()
                    && viewport_mpp.is_finite()
                    && viewport_mpp <= MAX_DEM_MOSAIC_REGIONAL_EXIT_MPP
                    && dm.visible_open_count() > 0
            }
            LayerKind::CatalogMosaic(cm) => {
                !cm.is_too_coarse() && viewport_mpp.is_finite() && viewport_mpp <= VISUAL_EXIT_MPP
            }
        }
    }

    /// Contribute this active layer's VRAM appetite weights into `seen_streams`
    /// (deduplicating shared `StreamKey`s across layers) or `logical_extra`
    /// (for logical-pyramid mosaic layers).
    pub(super) fn contribute_appetite(
        &self,
        seen_streams: &mut Vec<(StreamKey, u64)>,
        logical_extra: &mut u64,
    ) {
        if !self.is_active() {
            return;
        }
        fn record_stream_appetite(seen_streams: &mut Vec<(StreamKey, u64)>, s: &LayerStream) {
            let key = s.stream_key();
            let weight = (s.observed_tile_bytes() as u64).max(1024);
            if let Some((_, existing)) = seen_streams.iter_mut().find(|(k, _)| *k == key) {
                *existing = (*existing).max(weight);
            } else {
                seen_streams.push((key, weight));
            }
        }
        match &self.kind {
            LayerKind::Timeline(tl) => {
                for s in tl.render_streams() {
                    record_stream_appetite(seen_streams, s);
                }
            }
            LayerKind::DemMosaic(dm) => {
                *logical_extra = logical_extra.saturating_add(dm.logical_appetite_weight_bytes());
            }
            LayerKind::CatalogMosaic(cm) => {
                *logical_extra = logical_extra.saturating_add(cm.logical_appetite_weight_bytes());
            }
            _ => {
                for s in self.streams() {
                    record_stream_appetite(seen_streams, s);
                }
            }
        }
    }

    pub(super) fn clear_wanted(&mut self) {
        match &mut self.kind {
            LayerKind::SingleRaster {
                asset, local_lens, ..
            } => {
                asset.clear_wanted();
                if let Some(lens) = local_lens.as_deref_mut() {
                    lens.clear_wanted();
                }
            }
            LayerKind::BandMath(bm) => bm.clear_wanted(),
            LayerKind::Timeline(tl) => tl.clear_all_wanted(),
            LayerKind::DemMosaic(dm) => dm.clear_all_wanted(),
            LayerKind::CatalogMosaic(cm) => cm.clear_all_wanted(),
        }
    }

    pub(super) fn cancel_async_loading(&mut self) {
        match &mut self.kind {
            LayerKind::Timeline(tl) => tl.cancel_all_loading(),
            LayerKind::DemMosaic(dm) => dm.cancel_all_loading(),
            LayerKind::CatalogMosaic(cm) => cm.cancel_all_loading(),
            LayerKind::BandMath(bm) => {
                for b in &mut bm.bands {
                    if let BandMathOperand::DemMosaic(d) = &mut b.operand {
                        d.cancel_all_loading();
                    }
                }
            }
            LayerKind::SingleRaster { .. } => {}
        }
    }
}

#[cfg(test)]
impl OverlayLayer {
    pub(super) fn from_scl_source_for_test(
        id: LayerId,
        path: PathBuf,
        source: Arc<dyn RasterSource>,
        frame: Frame,
    ) -> Self {
        Self::from_single_parts(SingleLayerInit {
            id,
            name: "SCL".to_owned(),
            origin: LayerOrigin::Local { path },
            source,
            frame,
            options: LayerInitOptions {
                visible: true,
                opacity: 1.0,
                crs_override: None,
                style: Some(LayerStyleSpec::sentinel2_scl()),
                local_lens: None,
            },
            relaid: 1,
        })
    }

    pub(super) fn style(&self) -> &LayerStyle {
        match &self.kind {
            LayerKind::SingleRaster { style, .. } => style,
            LayerKind::BandMath(_)
            | LayerKind::Timeline(_)
            | LayerKind::DemMosaic(_)
            | LayerKind::CatalogMosaic(_) => {
                panic!("style() called on non-SingleRaster layer")
            }
        }
    }

    pub(super) fn style_mut(&mut self) -> &mut LayerStyle {
        match &mut self.kind {
            LayerKind::SingleRaster { style, .. } => style,
            LayerKind::BandMath(_)
            | LayerKind::Timeline(_)
            | LayerKind::DemMosaic(_)
            | LayerKind::CatalogMosaic(_) => {
                panic!("style_mut() called on non-SingleRaster layer")
            }
        }
    }

    pub(super) fn set_pin_root(&mut self, pin_root: bool) {
        self.pin_root = pin_root;
    }

    /// Return this layer's standalone VRAM appetite weight in bytes (`0` when
    /// inactive).
    pub(super) fn appetite_weight_bytes(&self) -> u64 {
        let mut seen = Vec::new();
        let mut extra = 0u64;
        self.contribute_appetite(&mut seen, &mut extra);
        seen.into_iter()
            .fold(extra, |acc, (_, w)| acc.saturating_add(w))
    }

    pub(super) fn wanted(&self) -> &std::collections::HashSet<veldmap_core::tile::TileKey> {
        self.streams()
            .next()
            .expect("layer has at least one active stream")
            .wanted()
    }

    pub(super) fn wanted_shared(
        &self,
    ) -> Arc<std::sync::Mutex<std::collections::HashSet<veldmap_core::tile::TileKey>>> {
        self.streams()
            .next()
            .expect("layer has at least one active stream")
            .wanted_shared()
    }

    pub(super) fn replace_wanted(
        &mut self,
        tiles: impl IntoIterator<Item = veldmap_core::tile::TileKey>,
    ) {
        match &mut self.kind {
            LayerKind::SingleRaster { asset, .. } => asset.stream_mut().replace_wanted(tiles),
            LayerKind::BandMath(bm) => {
                if let Some(a) = bm.bands[0].as_asset_mut() {
                    a.stream_mut().replace_wanted(tiles);
                }
            }
            LayerKind::Timeline(tl) => {
                let active_idx = tl.active_idx();
                if let Some(content) = tl.epoch_content_mut(active_idx) {
                    match content {
                        SceneContent::Single(asset) => {
                            asset.stream_mut().replace_wanted(tiles);
                        }
                        SceneContent::BandSet { bands, .. } => {
                            bands[0].stream_mut().replace_wanted(tiles);
                        }
                    }
                }
            }
            LayerKind::DemMosaic(_) | LayerKind::CatalogMosaic(_) => {}
        }
    }
}
