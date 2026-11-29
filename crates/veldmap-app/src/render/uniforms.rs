//! GPU uniform buffer layouts and frame-wide dynamic uniform arena shared
//! across [`super::pipelines`], [`super::viewport`], [`super::overlay`],
//! [`super::vector`], and [`super::globe`].

use bytemuck::{Pod, Zeroable};

use crate::band_math::BandMathFormula;
use crate::colormap::PALETTE_LUT_LEN;
use crate::terrain::{ReliefBlendMode, ReliefMode};

/// Typed numeric shader stretch mode ID shared with `overlay_scientific.wgsl`.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ScientificStretchMode {
    Linear = 0,
    Log10Db = 1,
}

impl ScientificStretchMode {
    pub(super) const fn from_log10_db(log10_db: bool) -> Self {
        if log10_db {
            Self::Log10Db
        } else {
            Self::Linear
        }
    }

    pub(super) const fn as_u32(self) -> u32 {
        self as u32
    }
}

/// Typed numeric shader mode ID shared with `overlay_relief.wgsl`.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReliefShaderMode {
    Hillshade = 0,
    Slope = 1,
    Aspect = 2,
}

impl ReliefShaderMode {
    pub(super) const fn from_mode(mode: ReliefMode) -> Self {
        match mode {
            ReliefMode::Hillshade => Self::Hillshade,
            ReliefMode::Slope => Self::Slope,
            ReliefMode::Aspect => Self::Aspect,
        }
    }

    pub(super) const fn as_u32(self) -> u32 {
        self as u32
    }
}

/// Typed numeric blend mode ID shared with `overlay_relief.wgsl`.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReliefBlendShaderMode {
    Normal = 0,
    Multiply = 1,
}

impl ReliefBlendShaderMode {
    pub(super) const fn from_blend(blend: ReliefBlendMode) -> Self {
        match blend {
            ReliefBlendMode::Normal => Self::Normal,
            ReliefBlendMode::Multiply => Self::Multiply,
        }
    }

    pub(super) const fn as_u32(self) -> u32 {
        self as u32
    }
}

/// Typed numeric shader mode ID shared across [`BandMathReduceUniform`],
/// [`BandMathCompositeUniform`], `band_math_reduce.wgsl`, and
/// `band_math_composite.wgsl`.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CompositeShaderMode {
    /// Normalized difference `(A - B) / (A + B)`.
    NormalizedDiff = 0,
    /// Physical difference `A - B`.
    Difference = 1,
    /// Physical ratio `A / B`.
    Ratio = 2,
    /// 3-band physical RGB composite (also used with `blend: None` to bake Epoch A).
    RgbComposite = 3,
    /// Single-band scientific/SAR passthrough (`A`).
    SingleBandPassthrough = 4,
    /// Dual-epoch Band Math RGB cross-fade (`rgba0` vs live Epoch B `band0..2 + mask`).
    BandMathRgbCrossFade = 5,
    /// Dual-epoch Direct Display RGB cross-fade (`rgba0` vs `rgba1`).
    DirectDisplayCrossFade = 6,
    /// Single-slot `rgba0` scratch passthrough (alpha blend; used by `DemMosaic`
    /// Hillshade Normal, Slope, and Aspect).
    Rgba0Passthrough = 7,
    /// Single-slot `rgba0` shadow-calibrated linear-light Multiply drape (used
    /// by `DemMosaic` Hillshade Multiply with `composite_multiply`).
    Rgba0Multiply = 8,
}

impl CompositeShaderMode {
    pub(super) const fn from_formula(formula: BandMathFormula) -> Self {
        match formula {
            BandMathFormula::NormalizedDiff => Self::NormalizedDiff,
            BandMathFormula::Difference => Self::Difference,
            BandMathFormula::Ratio => Self::Ratio,
            BandMathFormula::RgbComposite => Self::RgbComposite,
        }
    }

    pub(super) const fn as_u32(self) -> u32 {
        self as u32
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct CameraUniform {
    pub(super) view_proj: [[f32; 4]; 4],
    pub(super) grid_step_deg: f32,
    pub(super) grid_width_px: f32,
    pub(super) polar_r_cap: f32,
    pub(super) _pad0: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct TileUniform {
    pub(super) offset_eye: [f32; 3],
    pub(super) tile_kind: f32,
    pub(super) uv_rect: [f32; 4],
    pub(super) grid_anchor: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct OverlayPatchUniform {
    pub(super) offset_eye: [f32; 3],
    pub(super) opacity: f32,
    pub(super) uv_rect: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct ScientificPatchUniform {
    pub(super) offset_eye: [f32; 3],
    pub(super) opacity: f32,
    pub(super) uv_rect: [f32; 4],
    pub(super) scale: f32,
    pub(super) offset: f32,
    pub(super) stretch_min: f32,
    pub(super) stretch_inv_range: f32,
    pub(super) stretch_mode: u32,
    pub(super) invert_colormap: u32,
    pub(super) mip_count: u32,
    pub(super) _pad0: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct CategoricalPatchUniform {
    pub(super) offset_eye: [f32; 3],
    pub(super) opacity: f32,
    pub(super) uv_rect: [f32; 4],
    pub(super) has_nodata: u32,
    pub(super) nodata_value: u32,
    pub(super) _pad0: u32,
    pub(super) _pad1: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct ReliefPatchUniform {
    pub(super) offset_eye: [f32; 3],
    pub(super) opacity: f32,
    pub(super) uv_rect: [f32; 4],
    pub(super) scale: f32,
    pub(super) offset: f32,
    pub(super) sun_azimuth_rad: f32,
    pub(super) sun_altitude_rad: f32,
    pub(super) z_factor: f32,
    pub(super) slope_inv_max_deg: f32,
    pub(super) relief_mode: u32,
    pub(super) blend_mode: u32,
    pub(super) carrier_level: u32,
    pub(super) invert_colormap: u32,
    pub(super) _pad0: u32,
    pub(super) _pad1: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct PaletteUniform {
    pub(super) entries: [[f32; 4]; PALETTE_LUT_LEN],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct VectorUniform {
    pub(super) offset_eye: [f32; 3],
    pub(super) point_radius_m: f32,
    pub(super) color: [f32; 4],
    pub(super) viewport_inv_size: [f32; 2],
    pub(super) stroke_half_width_px: f32,
    pub(super) hatch_spacing_px: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct ScratchClearUniform {
    pub(super) nan_bits: u32,
    pub(super) _pad0: u32,
    pub(super) _pad1: u32,
    pub(super) _pad2: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct ScratchSinglePatchUniform {
    pub(super) offset_eye: [f32; 3],
    pub(super) scale: f32,
    pub(super) uv_rect: [f32; 4],
    pub(super) offset: f32,
    pub(super) mip_count: u32,
    pub(super) has_nodata: u32,
    pub(super) nodata_value: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct ScratchMrtPatchUniform {
    pub(super) offset_eye: [f32; 3],
    pub(super) nan_bits: u32,
    pub(super) uv_rects: [[f32; 4]; 4],
    pub(super) scale_offsets: [[f32; 4]; 4],
    pub(super) mip_counts: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct BandMathReduceUniform {
    pub(super) mode: u32,
    pub(super) scl_mask_enabled: u32,
    pub(super) scl_mask_bits: u32,
    pub(super) nan_bits: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct BandMathCompositeUniform {
    pub(super) opacity: f32,
    pub(super) mode: u32,
    pub(super) stretch_min: f32,
    pub(super) stretch_inv_range: f32,
    pub(super) rgb_min: [f32; 4],
    pub(super) rgb_inv_range: [f32; 4],
    pub(super) invert_colormap: u32,
    pub(super) scl_mask_enabled: u32,
    pub(super) scl_mask_bits: u32,
    pub(super) diff_slot: u32,
}

/// Rust-side WGSL uniform struct layout descriptor computed directly from
/// `std::mem::size_of` and `std::mem::offset_of!` for `naga` layout parity
/// verification in integration tests.
#[cfg(any(test, feature = "test-support"))]
#[derive(Clone, Copy, Debug)]
pub struct UniformLayoutSpec {
    /// WGSL struct name as declared in the shader sources.
    pub wgsl_name: &'static str,
    /// Total byte size of the corresponding `#[repr(C)]` Rust uniform struct.
    pub size: usize,
    /// Field `(name, byte_offset)` pairs verified against the WGSL struct.
    pub fields: &'static [(&'static str, usize)],
}

/// Emit both compile-time `size_of` / `offset_of!` assertions and the
/// test-only [`UNIFORM_LAYOUT_SPECS`] table from a single canonical definition.
macro_rules! define_uniform_layouts {
    (
        $(
            $ty:ident ($size:expr) {
                $( $field:ident => $offset:expr ),* $(,)?
            }
        ),* $(,)?
    ) => {
        const _: () = {
            $(
                assert!(std::mem::size_of::<$ty>() == $size);
                $(
                    assert!(std::mem::offset_of!($ty, $field) == $offset);
                )*
            )*
        };

        /// Canonical Rust-side uniform layout table verified against all WGSL
        /// shaders by the `shader_codegen` integration test.
        #[cfg(any(test, feature = "test-support"))]
        pub const UNIFORM_LAYOUT_SPECS: &[UniformLayoutSpec] = &[
            $(
                UniformLayoutSpec {
                    wgsl_name: stringify!($ty),
                    size: std::mem::size_of::<$ty>(),
                    fields: &[
                        $( (stringify!($field), std::mem::offset_of!($ty, $field)) ),*
                    ],
                },
            )*
        ];
    };
}

define_uniform_layouts! {
    CameraUniform (80) {
        view_proj => 0,
        grid_step_deg => 64,
        grid_width_px => 68,
        polar_r_cap => 72,
    },
    TileUniform (48) {
        offset_eye => 0,
        tile_kind => 12,
        uv_rect => 16,
        grid_anchor => 32,
    },
    OverlayPatchUniform (32) {
        offset_eye => 0,
        opacity => 12,
        uv_rect => 16,
    },
    ScientificPatchUniform (64) {
        offset_eye => 0,
        opacity => 12,
        uv_rect => 16,
        scale => 32,
        offset => 36,
        stretch_min => 40,
        stretch_inv_range => 44,
        stretch_mode => 48,
        invert_colormap => 52,
        mip_count => 56,
    },
    CategoricalPatchUniform (48) {
        offset_eye => 0,
        opacity => 12,
        uv_rect => 16,
        has_nodata => 32,
        nodata_value => 36,
    },
    ReliefPatchUniform (80) {
        offset_eye => 0,
        opacity => 12,
        uv_rect => 16,
        scale => 32,
        offset => 36,
        sun_azimuth_rad => 40,
        sun_altitude_rad => 44,
        z_factor => 48,
        slope_inv_max_deg => 52,
        relief_mode => 56,
        blend_mode => 60,
        carrier_level => 64,
        invert_colormap => 68,
    },
    PaletteUniform (4096) {
        entries => 0,
    },
    VectorUniform (48) {
        offset_eye => 0,
        point_radius_m => 12,
        color => 16,
        viewport_inv_size => 32,
        stroke_half_width_px => 40,
        hatch_spacing_px => 44,
    },
    ScratchClearUniform (16) {
        nan_bits => 0,
    },
    ScratchSinglePatchUniform (48) {
        offset_eye => 0,
        scale => 12,
        uv_rect => 16,
        offset => 32,
        mip_count => 36,
        has_nodata => 40,
        nodata_value => 44,
    },
    ScratchMrtPatchUniform (160) {
        offset_eye => 0,
        nan_bits => 12,
        uv_rects => 16,
        scale_offsets => 80,
        mip_counts => 144,
    },
    BandMathReduceUniform (16) {
        mode => 0,
        scl_mask_enabled => 4,
        scl_mask_bits => 8,
        nan_bits => 12,
    },
    BandMathCompositeUniform (64) {
        opacity => 0,
        mode => 4,
        stretch_min => 8,
        stretch_inv_range => 12,
        rgb_min => 16,
        rgb_inv_range => 32,
        invert_colormap => 48,
        scl_mask_enabled => 52,
        scl_mask_bits => 56,
        diff_slot => 60,
    },
}

/// Number of typed dynamic-uniform bind-group slots backed by
/// [`DynamicUniformArena`].
pub(super) const UNIFORM_SLOT_COUNT: usize = 10;

/// Typed index into the frame-wide [`DynamicUniformArena`] bind-group slots and
/// [`super::pipelines::SharedLayouts`] dynamic-uniform layouts.
#[repr(usize)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum UniformSlot {
    Tile = 0,
    Overlay = 1,
    Scientific = 2,
    Categorical = 3,
    Relief = 4,
    Vector = 5,
    ScratchSingle = 6,
    ScratchMrt = 7,
    BandMathComposite = 8,
    BandMathReduce = 9,
}

struct UniformSlotSpec {
    layout_label: &'static str,
    bind_group_label: &'static str,
    binding_size: usize,
}

impl UniformSlot {
    pub(super) const ALL: [Self; UNIFORM_SLOT_COUNT] = [
        Self::Tile,
        Self::Overlay,
        Self::Scientific,
        Self::Categorical,
        Self::Relief,
        Self::Vector,
        Self::ScratchSingle,
        Self::ScratchMrt,
        Self::BandMathComposite,
        Self::BandMathReduce,
    ];

    pub(super) const fn index(self) -> usize {
        self as usize
    }

    const fn spec(self) -> UniformSlotSpec {
        match self {
            Self::Tile => UniformSlotSpec {
                layout_label: "globe per-tile dynamic uniform layout",
                bind_group_label: "arena tile dynamic uniform bind group",
                binding_size: std::mem::size_of::<TileUniform>(),
            },
            Self::Overlay => UniformSlotSpec {
                layout_label: "overlay patch dynamic uniform layout",
                bind_group_label: "arena overlay dynamic uniform bind group",
                binding_size: std::mem::size_of::<OverlayPatchUniform>(),
            },
            Self::Scientific => UniformSlotSpec {
                layout_label: "scientific overlay patch dynamic uniform layout",
                bind_group_label: "arena scientific overlay dynamic uniform bind group",
                binding_size: std::mem::size_of::<ScientificPatchUniform>(),
            },
            Self::Categorical => UniformSlotSpec {
                layout_label: "categorical overlay patch dynamic uniform layout",
                bind_group_label: "arena categorical overlay dynamic uniform bind group",
                binding_size: std::mem::size_of::<CategoricalPatchUniform>(),
            },
            Self::Relief => UniformSlotSpec {
                layout_label: "terrain relief overlay patch dynamic uniform layout",
                bind_group_label: "arena terrain relief overlay dynamic uniform bind group",
                binding_size: std::mem::size_of::<ReliefPatchUniform>(),
            },
            Self::Vector => UniformSlotSpec {
                layout_label: "vector dynamic uniform layout",
                bind_group_label: "arena vector dynamic uniform bind group",
                binding_size: std::mem::size_of::<VectorUniform>(),
            },
            Self::ScratchSingle => UniformSlotSpec {
                layout_label: "scratch single-band patch dynamic uniform layout",
                bind_group_label: "arena scratch single-band dynamic uniform bind group",
                binding_size: std::mem::size_of::<ScratchSinglePatchUniform>(),
            },
            Self::ScratchMrt => UniformSlotSpec {
                layout_label: "scratch MRT patch dynamic uniform layout",
                bind_group_label: "arena scratch MRT dynamic uniform bind group",
                binding_size: std::mem::size_of::<ScratchMrtPatchUniform>(),
            },
            Self::BandMathComposite => UniformSlotSpec {
                layout_label: "band-math composite dynamic uniform layout",
                bind_group_label: "arena band-math composite dynamic uniform bind group",
                binding_size: std::mem::size_of::<BandMathCompositeUniform>(),
            },
            Self::BandMathReduce => UniformSlotSpec {
                layout_label: "band-math reduce dynamic uniform layout",
                bind_group_label: "arena band-math reduce dynamic uniform bind group",
                binding_size: std::mem::size_of::<BandMathReduceUniform>(),
            },
        }
    }

    pub(super) const fn layout_label(self) -> &'static str {
        self.spec().layout_label
    }

    const fn bind_group_label(self) -> &'static str {
        self.spec().bind_group_label
    }

    pub(super) const fn binding_size(self) -> usize {
        self.spec().binding_size
    }
}

const _: () = {
    let mut i = 0;
    while i < UNIFORM_SLOT_COUNT {
        assert!(UniformSlot::ALL[i].index() == i);
        i += 1;
    }
};

struct UniformSlotEntry {
    label: &'static str,
    binding_size: usize,
    layout: wgpu::BindGroupLayout,
    bind_group: wgpu::BindGroup,
}

fn dynamic_uniform_bind_group(
    device: &wgpu::Device,
    label: &str,
    layout: &wgpu::BindGroupLayout,
    buffer: &wgpu::Buffer,
    binding_size: usize,
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some(label),
        layout,
        entries: &[wgpu::BindGroupEntry {
            binding: 0,
            resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                buffer,
                offset: 0,
                size: wgpu::BufferSize::new(binding_size as u64),
            }),
        }],
    })
}

/// Frame-wide dynamic uniform arena shared across globe body, post-body
/// display/scientific/categorical raster overlays, Band Math scratch
/// (`ScratchSingle`, `ScratchMrt`) and composite passes, vector overlays, and
/// graticule passes.
pub(super) struct DynamicUniformArena {
    alignment: u32,
    staging: Vec<u8>,
    last_offset: usize,
    buffer: wgpu::Buffer,
    capacity_bytes: usize,
    slots: [UniformSlotEntry; UNIFORM_SLOT_COUNT],
}

impl DynamicUniformArena {
    pub(super) fn new(
        device: &wgpu::Device,
        layouts: &[wgpu::BindGroupLayout; UNIFORM_SLOT_COUNT],
    ) -> Self {
        let alignment = device.limits().min_uniform_buffer_offset_alignment.max(1);
        let min_slot = alignment as usize;
        let initial_bytes = (128 * min_slot).max(4096);
        let buffer = Self::create_buffer(device, initial_bytes);
        let slots = std::array::from_fn(|idx| {
            let slot = UniformSlot::ALL[idx];
            let label = slot.bind_group_label();
            let binding_size = slot.binding_size();
            let layout = &layouts[idx];
            let bind_group =
                dynamic_uniform_bind_group(device, label, layout, &buffer, binding_size);
            UniformSlotEntry {
                label,
                binding_size,
                layout: layout.clone(),
                bind_group,
            }
        });
        Self {
            alignment,
            staging: Vec::with_capacity(initial_bytes),
            last_offset: 0,
            buffer,
            capacity_bytes: initial_bytes,
            slots,
        }
    }

    fn create_buffer(device: &wgpu::Device, size_bytes: usize) -> wgpu::Buffer {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("frame dynamic uniform arena"),
            size: size_bytes.max(256) as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        })
    }

    pub(super) fn reset(&mut self) {
        self.staging.clear();
        self.last_offset = 0;
    }

    /// Append `value` at the next hardware-aligned dynamic offset and return
    /// that byte offset for `RenderPass::set_bind_group`.
    pub(super) fn push<T: Pod>(&mut self, value: &T) -> u32 {
        let align = self.alignment as usize;
        let offset = self.staging.len().div_ceil(align) * align;
        if offset > self.staging.len() {
            self.staging.resize(offset, 0);
        }
        let bytes = bytemuck::bytes_of(value);
        self.staging.extend_from_slice(bytes);
        self.last_offset = offset;
        offset as u32
    }

    /// Ensure the GPU arena buffer fits all pushed uniforms plus the final
    /// entry's declared binding range, then upload the frame's staging bytes
    /// in a single write.
    pub(super) fn flush(&mut self, device: &wgpu::Device, queue: &wgpu::Queue) {
        if self.staging.is_empty() {
            return;
        }
        let max_binding = self
            .slots
            .iter()
            .map(|slot| slot.binding_size)
            .max()
            .unwrap_or(0);
        let copy_len = self.staging.len().div_ceil(4) * 4;
        let required_bytes = copy_len.max(self.last_offset.saturating_add(max_binding));
        if required_bytes > self.capacity_bytes {
            let next_cap = required_bytes.next_power_of_two().max(4096);
            self.buffer = Self::create_buffer(device, next_cap);
            for slot in &mut self.slots {
                slot.bind_group = dynamic_uniform_bind_group(
                    device,
                    slot.label,
                    &slot.layout,
                    &self.buffer,
                    slot.binding_size,
                );
            }
            self.capacity_bytes = next_cap;
        }
        if copy_len > self.staging.len() {
            self.staging.resize(copy_len, 0);
        }
        queue.write_buffer(&self.buffer, 0, &self.staging[..copy_len]);
    }

    pub(super) fn bind_group(&self, slot: UniformSlot) -> &wgpu::BindGroup {
        &self.slots[slot.index()].bind_group
    }
}
