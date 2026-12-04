//! Band inventory, external radiometric metadata merging, per-band nodata
//! resolution, and initial display-stretch setup for [`super::TiffSource`].

use veldmap_core::tile::{BandKey, PixelFormat};

use crate::pipeline::{BandInfo, DisplayMapping, ExternalBandMeta};

use super::gdal_meta::GdalMetadata;
use super::ifd::{CachedIfd, Photometric};
use super::view::{identity_display_mapping, needs_display_stretch, uniform_display_nodata};

fn build_band_infos(
    base_ifd: &CachedIfd,
    overview_ifds: &[CachedIfd],
    nodata_f64: Option<f64>,
    gdal_meta: &GdalMetadata,
) -> Vec<BandInfo> {
    let mut bands = Vec::with_capacity(1 + usize::from(base_ifd.data_bands));
    bands.push(BandInfo::display(
        base_ifd.sample_type,
        usize::from(base_ifd.samples_per_pixel),
        base_ifd.alpha_channel().is_some(),
        nodata_f64,
    ));

    let is_palette = base_ifd.photometric == Photometric::Palette;
    for b in 0..base_ifd.samples_per_pixel {
        if base_ifd.alpha_channel() == Some(usize::from(b)) {
            continue;
        }
        let gmeta = gdal_meta.for_band(b);
        let pixel_format = if is_palette {
            base_ifd
                .sample_type
                .categorical_pixel_format()
                .unwrap_or(PixelFormat::R8Uint)
        } else {
            PixelFormat::R32Float
        };
        let default_name = if base_ifd.photometric == Photometric::Rgb && b < 4 {
            match b {
                0 => Some("Red".to_owned()),
                1 => Some("Green".to_owned()),
                2 => Some("Blue".to_owned()),
                3 => Some("NIR / Band 4".to_owned()),
                _ => None,
            }
        } else if is_palette {
            Some("Class Index".to_owned())
        } else {
            None
        };
        let has_sparse_chunks = base_ifd.band_has_sparse_chunks(usize::from(b))
            || overview_ifds
                .iter()
                .any(|ov| ov.band_has_sparse_chunks(usize::from(b)));
        bands.push(BandInfo {
            band_key: BandKey::Index(b),
            index: b,
            name: gmeta.description.or(default_name),
            units: gmeta.units,
            pixel_format,
            sample_type: base_ifd.sample_type,
            scale: gmeta.scale.unwrap_or(1.0),
            offset: gmeta.offset.unwrap_or(0.0),
            has_embedded_scale_offset: gmeta.scale.is_some() || gmeta.offset.is_some(),
            nodata: gmeta.nodata.or(nodata_f64),
            channels: 1,
            has_alpha: false,
            has_sparse_chunks,
        });
    }
    bands
}

/// Resolved per-band metadata, nodata values, and initial display stretch for
/// an opened [`super::TiffSource`].
pub(super) struct BandsAndStretch {
    pub(super) bands: Vec<BandInfo>,
    pub(super) per_band_nodata: Vec<Option<f64>>,
    pub(super) display_nodata: Option<f64>,
    pub(super) initial_mapping: Option<DisplayMapping>,
}

/// Build [`BandInfo`] descriptors, merge fallback `external_bands` metadata,
/// resolve per-band and display nodata values, and compute any identity initial
/// [`DisplayMapping`] for `base_ifd`.
pub(super) fn build_bands_and_stretch(
    base_ifd: &CachedIfd,
    overview_ifds: &[CachedIfd],
    file_nodata: Option<f64>,
    gdal_meta: &GdalMetadata,
    external_bands: &[ExternalBandMeta],
) -> BandsAndStretch {
    let mut bands = build_band_infos(base_ifd, overview_ifds, file_nodata, gdal_meta);
    if !external_bands.is_empty() {
        for band in &mut bands {
            let BandKey::Index(b) = band.band_key else {
                continue;
            };
            let Some(ext) = external_bands.get(usize::from(b)) else {
                continue;
            };
            if !band.has_embedded_scale_offset && (ext.scale.is_some() || ext.offset.is_some()) {
                let scale = ext.scale.unwrap_or(1.0);
                let offset = ext.offset.unwrap_or(0.0);
                if scale.is_finite() && scale != 0.0 && offset.is_finite() {
                    band.scale = scale;
                    band.offset = offset;
                }
            }
            if band.nodata.is_none()
                && let Some(nd) = ext.nodata
                && (nd.is_finite() || nd.is_nan())
            {
                band.nodata = Some(nd);
            }
            if band.units.is_none()
                && let Some(unit) = ext.unit.as_deref().map(str::trim).filter(|s| !s.is_empty())
            {
                band.units = Some(unit.to_owned());
            }
        }
    }

    let mut per_band_nodata = vec![file_nodata; usize::from(base_ifd.samples_per_pixel)];
    for info in &bands {
        if let BandKey::Index(b) = info.band_key
            && let Some(slot) = per_band_nodata.get_mut(usize::from(b))
        {
            *slot = info.nodata;
        }
    }
    let display_nodata = file_nodata.or_else(|| {
        uniform_display_nodata(&per_band_nodata, base_ifd.pixel_layout.colors().max(1))
    });
    if let Some(nd) = display_nodata
        && let Some(display) = bands.iter_mut().find(|b| b.band_key == BandKey::Display)
        && display.nodata.is_none()
    {
        display.nodata = Some(nd);
    }
    let initial_mapping = (!needs_display_stretch(base_ifd))
        .then(|| identity_display_mapping(base_ifd, display_nodata));
    BandsAndStretch {
        bands,
        per_band_nodata,
        display_nodata,
        initial_mapping,
    }
}
