//! Lazy shared viewport-sized `R32Float` + `R8Uint` + `R8Unorm` +
//! `Rgba8UnormSrgb` scratch target pool ([`ScratchTargetPool`]) for
//! screen-space Band Math, tri-state `QA` masking, and dual-epoch
//! `TemporalDiff` / `TemporalCrossFade` passes.
//!
//! Scratch targets strictly use `RENDER_ATTACHMENT | TEXTURE_BINDING` (never
//! `TRANSIENT_ATTACHMENT`), are allocated lazily for the exact active
//! [`ScratchDemand`] (`0..=4` `R32Float`, optional tri-state `R8Uint` QA mask,
//! optional `R8Unorm` multi-scene Epoch A QA matte, and `0..=2`
//! `Rgba8UnormSrgb`), and are released immediately when no scratch-using layer
//! is visible.

use wgpu::util::DeviceExt;

use super::pipelines::ScratchPipelines;
use super::uniforms::ScratchClearUniform;

/// Quiet-NaN bit pattern (`0x7FC0_0000u`) passed via runtime uniform to
/// `scratch_nan_fill.wgsl` (avoiding WGSL compile-time NaN const-eval).
pub(super) const QUIET_NAN_BITS: u32 = 0x7FC0_0000;

/// Viewport scratch target requirements aggregated across active analytical
/// layers (Band Math, dual-epoch scalar diff, dual-epoch RGB cross-fade, and
/// DEM/Display mosaic scratch targets).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ScratchDemand {
    /// Maximum concurrent `R32Float` band targets required (`0..=4`).
    pub(crate) float_bands: usize,
    /// Whether a tri-state `R8Uint` QA mask target (`0` clear, `1` swath
    /// nodata, `2` in-footprint masked) is required.
    pub(crate) needs_u8_mask: bool,
    /// Whether a `1 B/px` `R8Unorm` Epoch A QA matte accumulation target is
    /// required (strictly multi-scene Epoch A `TemporalDiff` with active QA;
    /// single-scene Epoch A uses the zero-VRAM `-INFINITY` fast path).
    pub(crate) needs_epoch_a_qa_matte: bool,
    /// Maximum concurrent `Rgba8UnormSrgb` scratch targets required (`0..=2`).
    pub(crate) rgba_targets: usize,
}

impl ScratchDemand {
    /// Zero scratch targets required.
    pub(crate) const NONE: Self = Self {
        float_bands: 0,
        needs_u8_mask: false,
        needs_epoch_a_qa_matte: false,
        rgba_targets: 0,
    };

    /// Single `Rgba8UnormSrgb` scratch target (`DisplayMosaic`, `DemMosaic`).
    pub(crate) const SINGLE_RGBA: Self = Self {
        float_bands: 0,
        needs_u8_mask: false,
        needs_epoch_a_qa_matte: false,
        rgba_targets: 1,
    };

    /// Dual `Rgba8UnormSrgb` scratch targets (`DirectDisplay` cross-fade).
    pub(crate) const DUAL_RGBA: Self = Self {
        float_bands: 0,
        needs_u8_mask: false,
        needs_epoch_a_qa_matte: false,
        rgba_targets: 2,
    };

    /// Single-epoch Band Math scratch demand (`1..=4` `R32Float`, optional
    /// tri-state `R8Uint` mask, `1` `Rgba8UnormSrgb` when multi-scene).
    pub(crate) const fn band_math(
        required_bands: usize,
        needs_u8_mask: bool,
        multi_scene: bool,
    ) -> Self {
        let fb = if required_bands > 4 {
            4
        } else {
            required_bands
        };
        Self {
            float_bands: fb,
            needs_u8_mask,
            needs_epoch_a_qa_matte: false,
            rgba_targets: if multi_scene { 1 } else { 0 },
        }
    }

    /// Dual-epoch scalar diff scratch demand (`1..=3` input bands + `1`
    /// Epoch A reduction slot = `<= 4` `R32Float`, optional tri-state `R8Uint`
    /// mask, optional `R8Unorm` Epoch A QA matte when Epoch A is multi-scene
    /// with active QA, `1` `Rgba8UnormSrgb` when Epoch B is multi-scene).
    pub(crate) const fn temporal_diff(
        input_bands: usize,
        needs_u8_mask: bool,
        multi_scene_a_qa: bool,
        multi_scene_b: bool,
    ) -> Self {
        let clamped = if input_bands < 1 {
            1
        } else if input_bands > 3 {
            3
        } else {
            input_bands
        };
        Self {
            float_bands: clamped + 1,
            needs_u8_mask,
            needs_epoch_a_qa_matte: multi_scene_a_qa,
            rgba_targets: if multi_scene_b { 1 } else { 0 },
        }
    }

    /// Dual-epoch Band Math cross-fade scratch demand (`1..=4` `R32Float` input
    /// bands for scalar or 3-band RGB, optional tri-state `R8Uint` mask, and
    /// `2` `Rgba8UnormSrgb` targets baking Epoch A → `rgba_views[0]` and
    /// Epoch B → `rgba_views[1]` for unified `scratch_present.wgsl` compositing).
    pub(crate) const fn band_math_cross_fade(required_bands: usize, needs_u8_mask: bool) -> Self {
        let fb = if required_bands < 1 {
            1
        } else if required_bands > 4 {
            4
        } else {
            required_bands
        };
        Self {
            float_bands: fb,
            needs_u8_mask,
            needs_epoch_a_qa_matte: false,
            rgba_targets: 2,
        }
    }

    /// Whether zero scratch targets of any kind are requested.
    pub(crate) const fn is_empty(self) -> bool {
        self.float_bands == 0
            && !self.needs_u8_mask
            && !self.needs_epoch_a_qa_matte
            && self.rgba_targets == 0
    }

    /// Combine two demands into the shared pool capacity covering both.
    pub(crate) const fn merge(self, other: Self) -> Self {
        Self {
            float_bands: if self.float_bands >= other.float_bands {
                self.float_bands
            } else {
                other.float_bands
            },
            needs_u8_mask: self.needs_u8_mask || other.needs_u8_mask,
            needs_epoch_a_qa_matte: self.needs_epoch_a_qa_matte || other.needs_epoch_a_qa_matte,
            rgba_targets: if self.rgba_targets >= other.rgba_targets {
                self.rgba_targets
            } else {
                other.rgba_targets
            },
        }
    }
}

/// Compute exact VRAM bytes occupied by viewport offscreen + scratch targets
/// (`OffscreenTarget` = `8 B/px`, each `R32Float` scratch = `4 B/px`, optional
/// tri-state `R8Uint` mask = `1 B/px`, optional `R8Unorm` Epoch A QA matte =
/// `1 B/px`, each `Rgba8UnormSrgb` scratch = `4 B/px`).
pub(crate) fn estimate_viewport_target_vram_bytes(
    width: u32,
    height: u32,
    demand: ScratchDemand,
) -> usize {
    if width == 0 || height == 0 {
        return 0;
    }
    let pixels = (width as usize).saturating_mul(height as usize);
    let offscreen_bpp = 8usize; // Rgba8UnormSrgb (4) + Depth32Float (4)
    let scratch_bpp = demand.float_bands.min(4).saturating_mul(4)
        + usize::from(demand.needs_u8_mask)
        + usize::from(demand.needs_epoch_a_qa_matte)
        + demand.rgba_targets.min(2).saturating_mul(4);
    pixels.saturating_mul(offscreen_bpp.saturating_add(scratch_bpp))
}

struct AllocatedScratch {
    width: u32,
    height: u32,
    float_views: Vec<wgpu::TextureView>,
    mask_view: Option<wgpu::TextureView>,
    epoch_a_qa_matte_view: Option<wgpu::TextureView>,
    rgba_views: Vec<wgpu::TextureView>,
    composite_bind_group: Option<wgpu::BindGroup>,
    rgba_bind_group: Option<wgpu::BindGroup>,
    /// Non-overlapping read-only reduce bind groups for `N = 1, 2, 3` input
    /// bands (`index = N - 1`): binds ONLY `float_views[0..N]` + `mask` (never
    /// `float_views[N]`, which is the render attachment).
    reduce_bind_groups: [Option<wgpu::BindGroup>; 3],
}

#[cfg(any(test, feature = "test-support"))]
impl AllocatedScratch {
    fn vram_bytes(&self) -> usize {
        let pixels = (self.width as usize).saturating_mul(self.height as usize);
        let bpp = self.float_views.len().saturating_mul(4)
            + usize::from(self.mask_view.is_some())
            + usize::from(self.epoch_a_qa_matte_view.is_some())
            + self.rgba_views.len().saturating_mul(4);
        pixels.saturating_mul(bpp)
    }
}

/// Lazily allocated shared viewport scratch targets (`0..=4` `R32Float`,
/// optional tri-state `R8Uint` QA mask, optional `R8Unorm` multi-scene Epoch A
/// QA matte, `0..=2` `Rgba8UnormSrgb`) plus immutable 1×1 dummy textures and
/// the runtime quiet-NaN clear uniform buffer.
pub(super) struct ScratchTargetPool {
    _nan_clear_buffer: wgpu::Buffer,
    nan_clear_bind_group: wgpu::BindGroup,
    dummy_float_view: wgpu::TextureView,
    dummy_mask_view: wgpu::TextureView,
    dummy_epoch_a_qa_matte_view: wgpu::TextureView,
    dummy_rgba_view: wgpu::TextureView,
    allocated: Option<AllocatedScratch>,
}

fn create_dummy_1x1_view(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    label: &'static str,
    format: wgpu::TextureFormat,
    texel_bytes: &[u8],
) -> wgpu::TextureView {
    let size = wgpu::Extent3d {
        width: 1,
        height: 1,
        depth_or_array_layers: 1,
    };
    let tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    queue.write_texture(
        tex.as_image_copy(),
        texel_bytes,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(texel_bytes.len() as u32),
            rows_per_image: Some(1),
        },
        size,
    );
    tex.create_view(&wgpu::TextureViewDescriptor::default())
}

fn create_scratch_view(
    device: &wgpu::Device,
    label: &'static str,
    size: wgpu::Extent3d,
    format: wgpu::TextureFormat,
) -> wgpu::TextureView {
    let tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        // Never combine `TRANSIENT_ATTACHMENT` with `TEXTURE_BINDING`.
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    });
    tex.create_view(&wgpu::TextureViewDescriptor::default())
}

fn create_texture_views_bind_group(
    device: &wgpu::Device,
    label: &'static str,
    layout: &wgpu::BindGroupLayout,
    views: &[&wgpu::TextureView],
) -> wgpu::BindGroup {
    let entries: Vec<wgpu::BindGroupEntry<'_>> = views
        .iter()
        .enumerate()
        .map(|(binding, view)| wgpu::BindGroupEntry {
            binding: binding as u32,
            resource: wgpu::BindingResource::TextureView(view),
        })
        .collect();
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some(label),
        layout,
        entries: &entries,
    })
}

impl ScratchTargetPool {
    pub(super) fn new(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        pipelines: &ScratchPipelines,
    ) -> Self {
        let clear_u = ScratchClearUniform {
            nan_bits: QUIET_NAN_BITS,
            _pad0: 0,
            _pad1: 0,
            _pad2: 0,
        };
        let nan_clear_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("scratch quiet-NaN clear uniform"),
            contents: bytemuck::bytes_of(&clear_u),
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let nan_clear_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("scratch quiet-NaN clear bind group"),
            layout: &pipelines.clear_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: nan_clear_buffer.as_entire_binding(),
            }],
        });

        let dummy_float_view = create_dummy_1x1_view(
            device,
            queue,
            "scratch 1x1 dummy R32Float",
            wgpu::TextureFormat::R32Float,
            &QUIET_NAN_BITS.to_ne_bytes(),
        );
        // Tri-state QA mask scratch: `0u` = clear / uncovered.
        let dummy_mask_view = create_dummy_1x1_view(
            device,
            queue,
            "scratch 1x1 dummy R8Uint",
            wgpu::TextureFormat::R8Uint,
            &[0u8],
        );
        // Multi-scene Epoch A QA matte scratch: `0u8` (`0.0`) = unmasked.
        let dummy_epoch_a_qa_matte_view = create_dummy_1x1_view(
            device,
            queue,
            "scratch 1x1 dummy R8Unorm Epoch A QA matte",
            wgpu::TextureFormat::R8Unorm,
            &[0u8],
        );
        let dummy_rgba_view = create_dummy_1x1_view(
            device,
            queue,
            "scratch 1x1 dummy Rgba8UnormSrgb",
            wgpu::TextureFormat::Rgba8UnormSrgb,
            &[0, 0, 0, 0],
        );

        Self {
            _nan_clear_buffer: nan_clear_buffer,
            nan_clear_bind_group,
            dummy_float_view,
            dummy_mask_view,
            dummy_epoch_a_qa_matte_view,
            dummy_rgba_view,
            allocated: None,
        }
    }

    /// Ensure scratch targets match `(width, height, demand)`, releasing all
    /// scratch VRAM immediately when `demand.is_empty()`.
    pub(super) fn ensure(
        &mut self,
        device: &wgpu::Device,
        pipelines: &ScratchPipelines,
        width: u32,
        height: u32,
        demand: ScratchDemand,
    ) {
        let float_bands = demand.float_bands.min(4);
        let needs_mask = demand.needs_u8_mask;
        let needs_epoch_a_qa_matte = demand.needs_epoch_a_qa_matte;
        let rgba_targets = demand.rgba_targets.min(2);
        if demand.is_empty() || width == 0 || height == 0 {
            self.allocated = None;
            return;
        }
        if let Some(cur) = &self.allocated
            && cur.width == width
            && cur.height == height
            && cur.float_views.len() == float_bands
            && cur.mask_view.is_some() == needs_mask
            && cur.epoch_a_qa_matte_view.is_some() == needs_epoch_a_qa_matte
            && cur.rgba_views.len() == rgba_targets
        {
            return;
        }

        let normalized = ScratchDemand {
            float_bands,
            needs_u8_mask: needs_mask,
            needs_epoch_a_qa_matte,
            rgba_targets,
        };
        self.allocated =
            Some(self.build_allocated_scratch(device, pipelines, width, height, normalized));
    }

    fn build_allocated_scratch(
        &self,
        device: &wgpu::Device,
        pipelines: &ScratchPipelines,
        width: u32,
        height: u32,
        demand: ScratchDemand,
    ) -> AllocatedScratch {
        let ScratchDemand {
            float_bands,
            needs_u8_mask: needs_mask,
            needs_epoch_a_qa_matte,
            rgba_targets,
        } = demand;
        let size = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let float_labels = [
            "band-math scratch R32Float [0]",
            "band-math scratch R32Float [1]",
            "band-math scratch R32Float [2]",
            "band-math scratch R32Float [3]",
        ];
        let float_views: Vec<wgpu::TextureView> = float_labels[..float_bands]
            .iter()
            .map(|&label| create_scratch_view(device, label, size, wgpu::TextureFormat::R32Float))
            .collect();

        let mask_view = needs_mask.then(|| {
            create_scratch_view(
                device,
                "band-math scratch R8Uint QA mask",
                size,
                wgpu::TextureFormat::R8Uint,
            )
        });

        let epoch_a_qa_matte_view = needs_epoch_a_qa_matte.then(|| {
            create_scratch_view(
                device,
                "temporal-diff scratch R8Unorm Epoch A QA matte",
                size,
                wgpu::TextureFormat::R8Unorm,
            )
        });

        let rgba_labels = ["scratch Rgba8UnormSrgb [0]", "scratch Rgba8UnormSrgb [1]"];
        let rgba_views: Vec<wgpu::TextureView> = rgba_labels[..rgba_targets]
            .iter()
            .map(|&label| {
                create_scratch_view(device, label, size, wgpu::TextureFormat::Rgba8UnormSrgb)
            })
            .collect();

        let view_for = |idx: usize| -> &wgpu::TextureView {
            float_views.get(idx).unwrap_or(&self.dummy_float_view)
        };
        let mask_binding = mask_view.as_ref().unwrap_or(&self.dummy_mask_view);
        let epoch_a_matte_binding = epoch_a_qa_matte_view
            .as_ref()
            .unwrap_or(&self.dummy_epoch_a_qa_matte_view);
        let composite_bind_group =
            (float_bands > 0 || needs_mask || needs_epoch_a_qa_matte).then(|| {
                create_texture_views_bind_group(
                    device,
                    "band-math composite scratch textures bind group",
                    &pipelines.composite_scratch_layout,
                    &[
                        view_for(0),
                        view_for(1),
                        view_for(2),
                        view_for(3),
                        mask_binding,
                        epoch_a_matte_binding,
                    ],
                )
            });

        let rgba_for = |idx: usize| -> &wgpu::TextureView {
            rgba_views.get(idx).unwrap_or(&self.dummy_rgba_view)
        };
        let rgba_bind_group = (rgba_targets > 0).then(|| {
            create_texture_views_bind_group(
                device,
                "scratch present rgba bind group (@group(0))",
                &pipelines.rgba_scratch_layout,
                &[rgba_for(0), rgba_for(1)],
            )
        });

        // Build non-overlapping reduce bind groups for `N = 1, 2, 3` whenever
        // `float_bands >= N + 1`: bind ONLY `float_views[0..N]` + `mask`, NEVER
        // `float_views[N]` (which serves as the reduce render target).
        let reduce_labels = [
            "band-math reduce non-overlapping bind group (N=1)",
            "band-math reduce non-overlapping bind group (N=2)",
            "band-math reduce non-overlapping bind group (N=3)",
        ];
        let reduce_bind_groups: [Option<wgpu::BindGroup>; 3] = std::array::from_fn(|idx| {
            let n = idx + 1;
            if float_bands <= n {
                return None;
            }
            let r_view = |slot: usize| -> &wgpu::TextureView {
                if slot < n {
                    &float_views[slot]
                } else {
                    &self.dummy_float_view
                }
            };
            Some(create_texture_views_bind_group(
                device,
                reduce_labels[idx],
                &pipelines.reduce_scratch_layout,
                &[r_view(0), r_view(1), r_view(2), mask_binding],
            ))
        });

        AllocatedScratch {
            width,
            height,
            float_views,
            mask_view,
            epoch_a_qa_matte_view,
            rgba_views,
            composite_bind_group,
            rgba_bind_group,
            reduce_bind_groups,
        }
    }

    pub(super) fn release(&mut self) {
        self.allocated = None;
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn vram_bytes(&self) -> usize {
        self.allocated
            .as_ref()
            .map_or(0, AllocatedScratch::vram_bytes)
    }

    pub(super) fn nan_clear_bind_group(&self) -> &wgpu::BindGroup {
        &self.nan_clear_bind_group
    }

    pub(super) fn float_views(&self) -> &[wgpu::TextureView] {
        self.allocated
            .as_ref()
            .map_or(&[], |a| a.float_views.as_slice())
    }

    pub(super) fn mask_view(&self) -> Option<&wgpu::TextureView> {
        self.allocated.as_ref().and_then(|a| a.mask_view.as_ref())
    }

    pub(super) fn epoch_a_qa_matte_view(&self) -> Option<&wgpu::TextureView> {
        self.allocated
            .as_ref()
            .and_then(|a| a.epoch_a_qa_matte_view.as_ref())
    }

    pub(super) fn rgba_views(&self) -> &[wgpu::TextureView] {
        self.allocated
            .as_ref()
            .map_or(&[], |a| a.rgba_views.as_slice())
    }

    pub(super) fn composite_bind_group(&self) -> Option<&wgpu::BindGroup> {
        self.allocated
            .as_ref()
            .and_then(|a| a.composite_bind_group.as_ref())
    }

    pub(super) fn rgba_bind_group(&self) -> Option<&wgpu::BindGroup> {
        self.allocated
            .as_ref()
            .and_then(|a| a.rgba_bind_group.as_ref())
    }

    /// Return the non-overlapping read-only reduce bind group for `input_bands`
    /// (`1..=3`), guaranteeing `float_views[input_bands]` is never bound while
    /// being written.
    pub(super) fn reduce_bind_group(&self, input_bands: usize) -> Option<&wgpu::BindGroup> {
        let idx = input_bands.checked_sub(1)?;
        self.allocated
            .as_ref()
            .and_then(|a| a.reduce_bind_groups.get(idx))
            .and_then(Option::as_ref)
    }
}
