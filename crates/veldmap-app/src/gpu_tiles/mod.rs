//! GPU tile ownership (`GpuTile`), VRAM-budgeted [`GpuTileCache`], and
//! bounded, coarsest-first [`PendingUploads`].
//!
//! `GpuTile` owns strictly its `Texture`, `TextureView`, `PixelFormat`,
//! dimensions (`width`, `height`, `valid_w`, `valid_h`, `gutter`), exact byte
//! size (including CPU-generated mip levels), and monotonic `tile_id: u64` —
//! never pipeline-specific `BindGroup`s or `view_formats`.

mod gpu_cache;
mod upload_queue;

use veldmap_core::tile::{PixelFormat, TileStreamSpec, max_mip_levels, mip_chain_byte_size};

pub use gpu_cache::{GpuTile, GpuTileCache};
pub(crate) use upload_queue::{DEFAULT_UPLOAD_BYTE_BUDGET, DEFAULT_UPLOAD_TIME_BUDGET};
pub use upload_queue::{
    PendingUploads, UploadBatchReport, UploadChannelClosed, UploadPassParams, UploadSender,
    WantedTileSet,
};

/// Estimated GPU byte footprint of one square `Rgba8UnormSrgb` display tile
/// (`tile_px x tile_px`) including its complete CPU-generated mip chain.
pub(crate) fn display_tile_mip_bytes(tile_px: u32) -> usize {
    tile_format_bytes(tile_px, PixelFormat::Rgba8UnormSrgb)
}

/// Estimated GPU byte footprint of one square tile (`tile_px x tile_px`) for
/// `format` (full mip chain for `Rgba8UnormSrgb` / `R32Float`; 1 mip for
/// discrete categorical `R8Uint` / `R16Uint`).
pub(crate) fn tile_format_bytes(tile_px: u32, format: PixelFormat) -> usize {
    tile_stream_bytes(tile_px, format, 0)
}

/// Estimated GPU byte footprint of one square tile (`valid_px x valid_px` plus
/// `2 * gutter` border texels) for `(format, gutter)`.
///
/// Guttered tiles (`gutter > 0`, e.g., `514×514` `R32Float` DEM relief tiles)
/// are strictly 1-mip (`1,056,784 B`), avoiding the ~32% permanent VRAM
/// appetite over-weighting of a full-mip `R32Float` estimate (`1,398,100 B`).
pub(crate) fn tile_stream_bytes(valid_px: u32, format: PixelFormat, gutter: u8) -> usize {
    let side = valid_px.saturating_add(2 * u32::from(gutter));
    let mips = if gutter > 0 {
        1
    } else {
        match format {
            PixelFormat::Rgba8UnormSrgb | PixelFormat::R32Float => max_mip_levels(side, side),
            PixelFormat::R8Uint | PixelFormat::R16Uint => 1,
        }
    };
    mip_chain_byte_size(side, side, format, mips).max(1)
}

/// Estimated GPU byte footprint of one square tile for a full [`TileStreamSpec`],
/// accounting for the complete CPU mip chain on lossless scientific `R16Uint`
/// optical streams (`2 B/px` + mips ≈ half of `R32Float`) while keeping
/// discrete categorical/QA `R8Uint`/`R16Uint` streams at 1 mip.
pub(crate) fn tile_spec_bytes(valid_px: u32, spec: TileStreamSpec) -> usize {
    if spec.is_scientific_u16() && spec.gutter == 0 {
        let mips = max_mip_levels(valid_px, valid_px);
        mip_chain_byte_size(valid_px, valid_px, PixelFormat::R16Uint, mips).max(1)
    } else {
        tile_stream_bytes(valid_px, spec.format, spec.gutter)
    }
}
