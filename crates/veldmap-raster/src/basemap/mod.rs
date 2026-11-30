//! Planetary basemap tile providers: virtual offline equirectangular basemap
//! tiling and memory-bounded PNG/JPEG web map-tile decoding.

use veldmap_core::tile::{DecodedTile, PixelFormat, QuadTileId};

use crate::RasterError;

mod bundled;
mod map_tile;
mod polar_rim;

pub use bundled::{BundledBasemap, BundledBasemapConfig};
pub use map_tile::{decode_map_tile_premultiplied_with_mipmaps, decode_map_tile_with_mipmaps};
pub use polar_rim::{
    POLAR_RIM_BINS, PolarRimPyramid, extract_srgb_rim_row, render_harmonic_polar_cap_with_mipmaps,
};

/// Maximum single virtual tile dimension accepted by basemap tile renderers.
const MAX_BASEMAP_TILE_DIM: u32 = 2048;

/// Validate `tile_px` against `1..=MAX_BASEMAP_TILE_DIM`.
fn validate_basemap_tile_dim(tile_px: u32) -> Result<(), RasterError> {
    if tile_px == 0 || tile_px > MAX_BASEMAP_TILE_DIM {
        return Err(RasterError::InvalidDimensions {
            width: tile_px,
            height: tile_px,
        });
    }
    Ok(())
}

/// Construct a [`RasterError::TileOutOfRange`] for `id`.
fn tile_out_of_range(id: QuadTileId) -> RasterError {
    RasterError::TileOutOfRange {
        scheme: id.scheme.into_tile_scheme(),
        level: id.level,
        x: id.x,
        y: id.y,
    }
}

/// Validate `tile_px`, `id.level <= max_level`, and `id.checked_grid_dims()`,
/// allocate a zeroed `tile_px x tile_px` RGBA8 buffer, invoke
/// `render(cols, rows, &mut data)`, and wrap the result in a [`DecodedTile`].
fn render_basemap_rgba8_tile(
    id: QuadTileId,
    tile_px: u32,
    max_level: u8,
    render: impl FnOnce(u32, u32, &mut [u8]),
) -> Result<DecodedTile, RasterError> {
    validate_basemap_tile_dim(tile_px)?;
    if id.level > max_level {
        return Err(tile_out_of_range(id));
    }
    let (cols, rows) = id
        .checked_grid_dims()
        .ok_or_else(|| tile_out_of_range(id))?;

    let tile_usize = tile_px as usize;
    let total_bytes = tile_usize
        .checked_mul(tile_usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or(RasterError::InvalidDimensions {
            width: tile_px,
            height: tile_px,
        })?;
    let mut data = vec![0u8; total_bytes];

    render(cols, rows, &mut data);

    DecodedTile::try_new(tile_px, tile_px, PixelFormat::Rgba8UnormSrgb, data).map_err(|_| {
        RasterError::InvalidDimensions {
            width: tile_px,
            height: tile_px,
        }
    })
}
