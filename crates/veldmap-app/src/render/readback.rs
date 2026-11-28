//! Offscreen `Rgba8UnormSrgb` GPU-to-CPU readback staging buffer
//! ([`OffscreenReadback`]) for clean-frame PNG export.

use super::viewport::OffscreenTarget;

/// Staging buffer holding a GPU-to-CPU copy of [`super::GlobeRenderer`]'s
/// offscreen `Rgba8UnormSrgb` color target with `256 B`-aligned rows.
pub struct OffscreenReadback {
    buffer: wgpu::Buffer,
    width: u32,
    height: u32,
    padded_bytes_per_row: u32,
}

impl OffscreenReadback {
    /// Physical pixel width of the captured offscreen color target.
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Physical pixel height of the captured offscreen color target.
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// Initiate a non-blocking `map_async(MapMode::Read)` on the staging
    /// buffer; call strictly after submitting the encoder that recorded the
    /// copy.
    pub fn map_async(
        &self,
        callback: impl FnOnce(Result<(), wgpu::BufferAsyncError>) + Send + 'static,
    ) {
        self.buffer
            .slice(..)
            .map_async(wgpu::MapMode::Read, callback);
    }

    /// Unpad the mapped staging buffer into tightly packed `width * height * 4`
    /// sRGB RGBA8 bytes and unmap the buffer.
    pub fn read_tight_rgba8(self) -> Result<Vec<u8>, String> {
        let row_bytes = (self.width as usize).saturating_mul(4);
        let stride = self.padded_bytes_per_row as usize;
        let height = self.height as usize;
        let mut out = Vec::with_capacity(row_bytes.saturating_mul(height));
        let map_res = {
            match self.buffer.slice(..).get_mapped_range() {
                Ok(mapped) => {
                    let mut truncated = None;
                    for row in 0..height {
                        let start = row.saturating_mul(stride);
                        let end = start.saturating_add(row_bytes);
                        if end > mapped.len() {
                            truncated = Some(format!(
                                "staging buffer truncated at row {row}/{height} ({end} > {})",
                                mapped.len()
                            ));
                            break;
                        }
                        out.extend_from_slice(&mapped[start..end]);
                    }
                    match truncated {
                        Some(msg) => Err(msg),
                        None => Ok(()),
                    }
                }
                Err(err) => Err(err.to_string()),
            }
        };
        self.buffer.unmap();
        map_res.map(|()| out)
    }
}

/// Encode a `256 B`-aligned GPU-to-CPU copy of `target`'s `Rgba8UnormSrgb`
/// color texture into a `MAP_READ` staging buffer.
pub(super) fn encode_offscreen_readback(
    device: &wgpu::Device,
    encoder: &mut wgpu::CommandEncoder,
    target: &OffscreenTarget,
) -> Option<OffscreenReadback> {
    if target.width == 0 || target.height == 0 {
        return None;
    }
    let unpadded_bpr = target.width.checked_mul(4)?;
    let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let padded_bytes_per_row = unpadded_bpr.div_ceil(align).checked_mul(align)?;
    let buffer_size = u64::from(padded_bytes_per_row).checked_mul(u64::from(target.height))?;
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("globe offscreen PNG readback staging"),
        size: buffer_size,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    encoder.copy_texture_to_buffer(
        target.color_texture.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded_bytes_per_row),
                rows_per_image: Some(target.height),
            },
        },
        wgpu::Extent3d {
            width: target.width,
            height: target.height,
            depth_or_array_layers: 1,
        },
    );
    Some(OffscreenReadback {
        buffer,
        width: target.width,
        height: target.height,
        padded_bytes_per_row,
    })
}
