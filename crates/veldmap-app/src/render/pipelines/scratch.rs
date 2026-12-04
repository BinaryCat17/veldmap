//! Analytical scratch-clear, single-band/MRT float scratch, tri-state
//! `R8Uint` `QaMaskSchema` scratch, direct-display & relief `Rgba8UnormSrgb`
//! scratch, non-overlapping Epoch A scalar reduce (+ `R8Unorm` multi-scene QA
//! matte), `BandMath` composite/bake, and `scratch_present.wgsl` pipelines.

use veldmap_core::tile::PixelFormat;

use super::super::bind_groups::TileBindGroupCache;
use super::super::overlay::{OverlayVertex, ReliefVertex};
use super::super::uniforms::{ScratchClearUniform, UniformSlot};
use super::super::{
    BAND_MATH_COMPOSITE_WGSL, BAND_MATH_MASK_WGSL, BAND_MATH_REDUCE_WGSL,
    BAND_MATH_SCRATCH_MRT_U16_WGSL, BAND_MATH_SCRATCH_MRT_WGSL, BAND_MATH_SCRATCH_U16_WGSL,
    BAND_MATH_SCRATCH_WGSL, OVERLAY_RELIEF_WGSL, OVERLAY_WGSL, SCRATCH_NAN_FILL_WGSL,
    SCRATCH_PRESENT_WGSL,
};
use super::{
    MeshPipelineSpec, SharedLayouts, color_target, create_fullscreen_pipeline,
    create_mesh_pipeline, pipeline_layout, relief_multiply_blend_state, srgb_target,
    texture_2d_layout_entry, uniform_buffer_layout, wgsl_module,
};

/// Owned scratch-clear, single-band/MRT float scratch, tri-state `R8Uint` QA
/// mask scratch, direct-display & relief `Rgba8UnormSrgb` scratch, Epoch A
/// scalar reduce (+ `R8Unorm` QA matte), `BandMath` composite/bake, and
/// fullscreen `scratch_present` pipelines.
pub(in crate::render) struct ScratchPipelines {
    pub(in crate::render) clear_layout: wgpu::BindGroupLayout,
    clear: [wgpu::RenderPipeline; 4],
    pub(in crate::render) band_single: wgpu::RenderPipeline,
    pub(in crate::render) band_single_u16: wgpu::RenderPipeline,
    band_mrt: [wgpu::RenderPipeline; 3], // 2, 3, 4 attachments (R32Float)
    band_mrt_u16: [wgpu::RenderPipeline; 3], // 2, 3, 4 attachments (R16Uint)
    pub(in crate::render) mask_u8: wgpu::RenderPipeline,
    /// `blend: None` Display pipeline targeting `Rgba8UnormSrgb` scratch slots
    /// for multi-scene `DisplayMosaic` and 0%-bleed-through Display RGB cross-fade.
    pub(in crate::render) display_scratch: wgpu::RenderPipeline,
    /// `blend: None` analytical Relief pipeline targeting `rgba_scratch[0]`
    /// (`Rgba8UnormSrgb`) for crack-free, double-multiply-free `DemMosaic`
    /// geocell compositing.
    pub(in crate::render) relief_scratch: wgpu::RenderPipeline,
    pub(in crate::render) reduce_scratch_layout: wgpu::BindGroupLayout,
    pub(in crate::render) reduce: wgpu::RenderPipeline,
    /// Companion `BlendOperation::Max` pass targeting `epoch_a_qa_matte`
    /// (`R8Unorm`) during multi-scene Epoch A `TemporalDiff` reductions so
    /// in-footprint QA-masked pixels across overlapping MGRS tiles / partial
    /// swaths preserve the slate QA matte without overwriting valid fallback
    /// scalars.
    pub(in crate::render) reduce_qa_matte: wgpu::RenderPipeline,
    pub(in crate::render) composite_scratch_layout: wgpu::BindGroupLayout,
    pub(in crate::render) rgba_scratch_layout: wgpu::BindGroupLayout,
    pub(in crate::render) composite: wgpu::RenderPipeline,
    /// `blend: None` variant of [`Self::composite`] for baking single/multi-scene
    /// `BandMath` or `BandMathRgb` epochs into `rgba_scratch[slot]`.
    pub(in crate::render) composite_rgba_bake: wgpu::RenderPipeline,
    /// Alpha-only (`ColorWrites::ALPHA`, `BlendOperation::Max`) companion pass
    /// marking in-footprint QA-masked pixels with sentinel alpha `128 / 255`
    /// during multi-scene scalar bakes without touching `.rgb` or clear pixels.
    pub(in crate::render) composite_rgba_qa_matte: wgpu::RenderPipeline,
    /// Fullscreen alpha-blending `scratch_present.wgsl` pipeline (2 bind groups:
    /// `@group(0)` `rgba0/rgba1`, `@group(1)` `ScratchPresentUniform`).
    pub(in crate::render) present_alpha: wgpu::RenderPipeline,
    /// Shadow-calibrated linear-light Multiply variant of [`Self::present_alpha`]
    /// for draping `DemMosaic` hillshades from `rgba_scratch[0]`.
    pub(in crate::render) present_multiply: wgpu::RenderPipeline,
}

impl ScratchPipelines {
    pub(in crate::render) fn clear_for_count(&self, count: usize) -> &wgpu::RenderPipeline {
        &self.clear[count.clamp(1, 4) - 1]
    }

    pub(in crate::render) fn mrt_for_format(
        &self,
        format: PixelFormat,
        count: usize,
    ) -> &wgpu::RenderPipeline {
        let idx = count.clamp(2, 4) - 2;
        match format {
            PixelFormat::R16Uint => &self.band_mrt_u16[idx],
            _ => &self.band_mrt[idx],
        }
    }
}

fn create_scratch_warp_pipeline(
    device: &wgpu::Device,
    label: &str,
    layout: &wgpu::PipelineLayout,
    module: &wgpu::ShaderModule,
    fragment_entry: &str,
    targets: &[Option<wgpu::ColorTargetState>],
) -> wgpu::RenderPipeline {
    create_mesh_pipeline(
        device,
        module,
        layout,
        MeshPipelineSpec {
            label,
            vertex_entry: "vs_main",
            vertex_layout: OverlayVertex::LAYOUT,
            fragment_entry,
            targets,
            cull_mode: Some(wgpu::Face::Back),
            depth_stencil: None,
        },
    )
}

fn create_nan_clear_pipelines(
    device: &wgpu::Device,
    r32f_target: &Option<wgpu::ColorTargetState>,
) -> (wgpu::BindGroupLayout, [wgpu::RenderPipeline; 4]) {
    let clear_shader = wgsl_module(device, "scratch quiet-NaN fill wgsl", SCRATCH_NAN_FILL_WGSL);
    let clear_layout = uniform_buffer_layout(
        device,
        "scratch quiet-NaN clear uniform layout",
        std::mem::size_of::<ScratchClearUniform>(),
        wgpu::ShaderStages::FRAGMENT,
        false,
    );
    let clear_pipeline_layout = pipeline_layout(
        device,
        "scratch quiet-NaN clear pipeline layout",
        &[Some(&clear_layout)],
    );
    let clear_specs = [
        ("scratch quiet-NaN clear pipeline (1x)", "fs_clear_1"),
        ("scratch quiet-NaN clear pipeline (2x)", "fs_clear_2"),
        ("scratch quiet-NaN clear pipeline (3x)", "fs_clear_3"),
        ("scratch quiet-NaN clear pipeline (4x)", "fs_clear_4"),
    ];
    let clear = std::array::from_fn(|idx| {
        let (label, entry) = clear_specs[idx];
        let targets: Vec<Option<wgpu::ColorTargetState>> =
            (0..=idx).map(|_| r32f_target.clone()).collect();
        create_fullscreen_pipeline(
            device,
            label,
            &clear_pipeline_layout,
            &clear_shader,
            entry,
            &targets,
        )
    });
    (clear_layout, clear)
}

struct ScratchBandPipelineSet {
    band_single: wgpu::RenderPipeline,
    band_single_u16: wgpu::RenderPipeline,
    band_mrt: [wgpu::RenderPipeline; 3],
    band_mrt_u16: [wgpu::RenderPipeline; 3],
}

fn create_scratch_band_pipelines(
    device: &wgpu::Device,
    layouts: &SharedLayouts,
    tile_bind_groups: &TileBindGroupCache,
    r32f_target: &Option<wgpu::ColorTargetState>,
) -> ScratchBandPipelineSet {
    let scratch_single_shader = wgsl_module(
        device,
        "band-math single scratch wgsl",
        BAND_MATH_SCRATCH_WGSL,
    );
    let scratch_single_layout = pipeline_layout(
        device,
        "band-math single scratch pipeline layout",
        &[
            Some(&layouts.camera_layout),
            Some(layouts.dynamic_uniform_layout(UniformSlot::ScratchBand)),
            Some(tile_bind_groups.r32f_layout()),
        ],
    );
    let band_single = create_scratch_warp_pipeline(
        device,
        "band-math single R32Float scratch pipeline",
        &scratch_single_layout,
        &scratch_single_shader,
        "fs_band_single",
        std::slice::from_ref(r32f_target),
    );

    let scratch_single_u16_shader = wgsl_module(
        device,
        "band-math single R16Uint scratch wgsl",
        BAND_MATH_SCRATCH_U16_WGSL,
    );
    let scratch_single_u16_layout = pipeline_layout(
        device,
        "band-math single R16Uint scratch pipeline layout",
        &[
            Some(&layouts.camera_layout),
            Some(layouts.dynamic_uniform_layout(UniformSlot::ScratchBand)),
            Some(tile_bind_groups.uint_layout()),
        ],
    );
    let band_single_u16 = create_scratch_warp_pipeline(
        device,
        "band-math single R16Uint scratch pipeline",
        &scratch_single_u16_layout,
        &scratch_single_u16_shader,
        "fs_band_single_u16",
        std::slice::from_ref(r32f_target),
    );

    let scratch_mrt_shader = wgsl_module(
        device,
        "band-math MRT scratch wgsl",
        BAND_MATH_SCRATCH_MRT_WGSL,
    );
    let scratch_mrt_layout = pipeline_layout(
        device,
        "band-math MRT scratch pipeline layout",
        &[
            Some(&layouts.camera_layout),
            Some(layouts.dynamic_uniform_layout(UniformSlot::ScratchMrt)),
            Some(tile_bind_groups.r32f_mrt_layout()),
        ],
    );
    let mrt_specs = [
        (
            "band-math MRT R32Float scratch pipeline (2x)",
            "fs_band_mrt2",
        ),
        (
            "band-math MRT R32Float scratch pipeline (3x)",
            "fs_band_mrt3",
        ),
        (
            "band-math MRT R32Float scratch pipeline (4x)",
            "fs_band_mrt4",
        ),
    ];
    let band_mrt = std::array::from_fn(|idx| {
        let (label, entry) = mrt_specs[idx];
        let targets: Vec<Option<wgpu::ColorTargetState>> =
            (0..(idx + 2)).map(|_| r32f_target.clone()).collect();
        create_scratch_warp_pipeline(
            device,
            label,
            &scratch_mrt_layout,
            &scratch_mrt_shader,
            entry,
            &targets,
        )
    });

    let scratch_mrt_u16_shader = wgsl_module(
        device,
        "band-math MRT R16Uint scratch wgsl",
        BAND_MATH_SCRATCH_MRT_U16_WGSL,
    );
    let scratch_mrt_u16_layout = pipeline_layout(
        device,
        "band-math MRT R16Uint scratch pipeline layout",
        &[
            Some(&layouts.camera_layout),
            Some(layouts.dynamic_uniform_layout(UniformSlot::ScratchMrt)),
            Some(tile_bind_groups.uint_mrt_layout()),
        ],
    );
    let mrt_u16_specs = [
        (
            "band-math MRT R16Uint scratch pipeline (2x)",
            "fs_band_mrt2_u16",
        ),
        (
            "band-math MRT R16Uint scratch pipeline (3x)",
            "fs_band_mrt3_u16",
        ),
        (
            "band-math MRT R16Uint scratch pipeline (4x)",
            "fs_band_mrt4_u16",
        ),
    ];
    let band_mrt_u16 = std::array::from_fn(|idx| {
        let (label, entry) = mrt_u16_specs[idx];
        let targets: Vec<Option<wgpu::ColorTargetState>> =
            (0..(idx + 2)).map(|_| r32f_target.clone()).collect();
        create_scratch_warp_pipeline(
            device,
            label,
            &scratch_mrt_u16_layout,
            &scratch_mrt_u16_shader,
            entry,
            &targets,
        )
    });

    ScratchBandPipelineSet {
        band_single,
        band_single_u16,
        band_mrt,
        band_mrt_u16,
    }
}

fn create_mask_pipeline(
    device: &wgpu::Device,
    layouts: &SharedLayouts,
    tile_bind_groups: &TileBindGroupCache,
) -> wgpu::RenderPipeline {
    let mask_shader = wgsl_module(
        device,
        "band-math R8Uint QA mask scratch wgsl",
        BAND_MATH_MASK_WGSL,
    );
    let mask_layout = pipeline_layout(
        device,
        "band-math R8Uint QA mask pipeline layout",
        &[
            Some(&layouts.camera_layout),
            Some(layouts.dynamic_uniform_layout(UniformSlot::ScratchMask)),
            Some(tile_bind_groups.uint_layout()),
        ],
    );
    create_scratch_warp_pipeline(
        device,
        "band-math R8Uint QA mask scratch pipeline",
        &mask_layout,
        &mask_shader,
        "fs_mask_u8",
        &[color_target(wgpu::TextureFormat::R8Uint, None)],
    )
}

fn create_rgba_source_scratch_pipelines(
    device: &wgpu::Device,
    layouts: &SharedLayouts,
    tile_bind_groups: &TileBindGroupCache,
) -> (wgpu::RenderPipeline, wgpu::RenderPipeline) {
    let no_blend = [color_target(wgpu::TextureFormat::Rgba8UnormSrgb, None)];

    let display_shader = wgsl_module(device, "overlay display scratch wgsl", OVERLAY_WGSL);
    let display_layout = pipeline_layout(
        device,
        "overlay display scratch pipeline layout",
        &[
            Some(&layouts.camera_layout),
            Some(layouts.dynamic_uniform_layout(UniformSlot::Overlay)),
            Some(tile_bind_groups.rgba8_layout()),
        ],
    );
    let display_scratch = create_scratch_warp_pipeline(
        device,
        "overlay display scratch warp-mesh pipeline (blend: None)",
        &display_layout,
        &display_shader,
        "fs_overlay",
        &no_blend,
    );

    let relief_shader = wgsl_module(device, "overlay relief scratch wgsl", OVERLAY_RELIEF_WGSL);
    let relief_layout = pipeline_layout(
        device,
        "overlay relief scratch pipeline layout",
        &[
            Some(&layouts.camera_layout),
            Some(layouts.dynamic_uniform_layout(UniformSlot::Relief)),
            Some(tile_bind_groups.r32f_layout()),
            Some(&layouts.palette_uniform_layout),
        ],
    );
    let relief_scratch = create_mesh_pipeline(
        device,
        &relief_shader,
        &relief_layout,
        MeshPipelineSpec {
            label: "overlay terrain relief scratch pipeline (blend: None)",
            vertex_entry: "vs_relief",
            vertex_layout: ReliefVertex::LAYOUT,
            fragment_entry: "fs_relief",
            targets: &no_blend,
            cull_mode: Some(wgpu::Face::Back),
            depth_stencil: None,
        },
    );
    (display_scratch, relief_scratch)
}

fn create_reduce_pipeline(
    device: &wgpu::Device,
    layouts: &SharedLayouts,
    r32f_target: &Option<wgpu::ColorTargetState>,
) -> (
    wgpu::BindGroupLayout,
    wgpu::RenderPipeline,
    wgpu::RenderPipeline,
) {
    let reduce_entries: [wgpu::BindGroupLayoutEntry; 4] = [
        texture_2d_layout_entry(0, wgpu::TextureSampleType::Float { filterable: false }),
        texture_2d_layout_entry(1, wgpu::TextureSampleType::Float { filterable: false }),
        texture_2d_layout_entry(2, wgpu::TextureSampleType::Float { filterable: false }),
        texture_2d_layout_entry(3, wgpu::TextureSampleType::Uint),
    ];
    let reduce_scratch_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("band-math reduce non-overlapping scratch textures layout"),
        entries: &reduce_entries,
    });
    let reduce_shader = wgsl_module(device, "band-math reduce wgsl", BAND_MATH_REDUCE_WGSL);
    let reduce_pipeline_layout = pipeline_layout(
        device,
        "band-math reduce pipeline layout",
        &[
            Some(&reduce_scratch_layout),
            Some(layouts.dynamic_uniform_layout(UniformSlot::BandMathReduce)),
        ],
    );
    let reduce = create_fullscreen_pipeline(
        device,
        "band-math Epoch A scalar reduce pipeline",
        &reduce_pipeline_layout,
        &reduce_shader,
        "fs_reduce",
        std::slice::from_ref(r32f_target),
    );
    let reduce_matte_target = Some(wgpu::ColorTargetState {
        format: wgpu::TextureFormat::R8Unorm,
        blend: Some(wgpu::BlendState {
            color: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::One,
                dst_factor: wgpu::BlendFactor::One,
                operation: wgpu::BlendOperation::Max,
            },
            alpha: wgpu::BlendComponent::REPLACE,
        }),
        write_mask: wgpu::ColorWrites::RED,
    });
    let reduce_qa_matte = create_fullscreen_pipeline(
        device,
        "band-math Epoch A R8Unorm QA matte max pipeline",
        &reduce_pipeline_layout,
        &reduce_shader,
        "fs_reduce_qa_matte",
        &[reduce_matte_target],
    );
    (reduce_scratch_layout, reduce, reduce_qa_matte)
}

struct CompositeAndPresentSet {
    composite_scratch_layout: wgpu::BindGroupLayout,
    rgba_scratch_layout: wgpu::BindGroupLayout,
    composite: wgpu::RenderPipeline,
    composite_rgba_bake: wgpu::RenderPipeline,
    composite_rgba_qa_matte: wgpu::RenderPipeline,
    present_alpha: wgpu::RenderPipeline,
    present_multiply: wgpu::RenderPipeline,
}

fn create_composite_and_present_pipelines(
    device: &wgpu::Device,
    layouts: &SharedLayouts,
) -> CompositeAndPresentSet {
    let composite_entries: [wgpu::BindGroupLayoutEntry; 6] = std::array::from_fn(|binding| {
        let sample_type = if binding == 4 {
            wgpu::TextureSampleType::Uint
        } else {
            wgpu::TextureSampleType::Float { filterable: false }
        };
        texture_2d_layout_entry(binding as u32, sample_type)
    });
    let composite_scratch_layout =
        device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("band-math composite scratch textures layout"),
            entries: &composite_entries,
        });

    let composite_shader = wgsl_module(
        device,
        "band-math fullscreen composite wgsl",
        BAND_MATH_COMPOSITE_WGSL,
    );
    // Only 3 bind groups: @group(0) float+mask scratch, @group(1) composite
    // uniform, @group(2) palette LUT.
    let composite_pipeline_layout = pipeline_layout(
        device,
        "band-math fullscreen composite pipeline layout",
        &[
            Some(&composite_scratch_layout),
            Some(layouts.dynamic_uniform_layout(UniformSlot::BandMathComposite)),
            Some(&layouts.palette_uniform_layout),
        ],
    );
    let composite = create_fullscreen_pipeline(
        device,
        "band-math fullscreen composite pipeline (depth-less)",
        &composite_pipeline_layout,
        &composite_shader,
        "fs_composite",
        &[srgb_target(wgpu::BlendState::ALPHA_BLENDING)],
    );
    let composite_rgba_bake = create_fullscreen_pipeline(
        device,
        "band-math fullscreen RGBA scratch bake pipeline (blend: None)",
        &composite_pipeline_layout,
        &composite_shader,
        "fs_composite",
        &[color_target(wgpu::TextureFormat::Rgba8UnormSrgb, None)],
    );
    let qa_matte_target = Some(wgpu::ColorTargetState {
        format: wgpu::TextureFormat::Rgba8UnormSrgb,
        blend: Some(wgpu::BlendState {
            color: wgpu::BlendComponent::REPLACE,
            alpha: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::One,
                dst_factor: wgpu::BlendFactor::One,
                operation: wgpu::BlendOperation::Max,
            },
        }),
        write_mask: wgpu::ColorWrites::ALPHA,
    });
    let composite_rgba_qa_matte = create_fullscreen_pipeline(
        device,
        "band-math fullscreen RGBA QA-matte alpha-max pipeline",
        &composite_pipeline_layout,
        &composite_shader,
        "fs_composite_qa_matte",
        &[qa_matte_target],
    );

    let rgba_entries: [wgpu::BindGroupLayoutEntry; 2] = [
        texture_2d_layout_entry(0, wgpu::TextureSampleType::Float { filterable: false }),
        texture_2d_layout_entry(1, wgpu::TextureSampleType::Float { filterable: false }),
    ];
    let rgba_scratch_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("scratch present rgba textures layout (@group(0))"),
        entries: &rgba_entries,
    });
    let present_shader = wgsl_module(
        device,
        "scratch present fullscreen wgsl",
        SCRATCH_PRESENT_WGSL,
    );
    let present_pipeline_layout = pipeline_layout(
        device,
        "scratch present fullscreen pipeline layout",
        &[
            Some(&rgba_scratch_layout),
            Some(layouts.dynamic_uniform_layout(UniformSlot::ScratchPresent)),
        ],
    );
    let present_alpha = create_fullscreen_pipeline(
        device,
        "scratch present alpha pipeline (depth-less)",
        &present_pipeline_layout,
        &present_shader,
        "fs_present",
        &[srgb_target(wgpu::BlendState::ALPHA_BLENDING)],
    );
    let present_multiply = create_fullscreen_pipeline(
        device,
        "scratch present multiply pipeline (depth-less)",
        &present_pipeline_layout,
        &present_shader,
        "fs_present",
        &[srgb_target(relief_multiply_blend_state())],
    );

    CompositeAndPresentSet {
        composite_scratch_layout,
        rgba_scratch_layout,
        composite,
        composite_rgba_bake,
        composite_rgba_qa_matte,
        present_alpha,
        present_multiply,
    }
}

pub(super) fn create_scratch_pipelines(
    device: &wgpu::Device,
    layouts: &SharedLayouts,
    tile_bind_groups: &TileBindGroupCache,
) -> ScratchPipelines {
    let r32f_target = color_target(wgpu::TextureFormat::R32Float, None);
    let (clear_layout, clear) = create_nan_clear_pipelines(device, &r32f_target);
    let bands = create_scratch_band_pipelines(device, layouts, tile_bind_groups, &r32f_target);
    let mask_u8 = create_mask_pipeline(device, layouts, tile_bind_groups);
    let (display_scratch, relief_scratch) =
        create_rgba_source_scratch_pipelines(device, layouts, tile_bind_groups);
    let (reduce_scratch_layout, reduce, reduce_qa_matte) =
        create_reduce_pipeline(device, layouts, &r32f_target);
    let cp = create_composite_and_present_pipelines(device, layouts);

    ScratchPipelines {
        clear_layout,
        clear,
        band_single: bands.band_single,
        band_single_u16: bands.band_single_u16,
        band_mrt: bands.band_mrt,
        band_mrt_u16: bands.band_mrt_u16,
        mask_u8,
        display_scratch,
        relief_scratch,
        reduce_scratch_layout,
        reduce,
        reduce_qa_matte,
        composite_scratch_layout: cp.composite_scratch_layout,
        rgba_scratch_layout: cp.rgba_scratch_layout,
        composite: cp.composite,
        composite_rgba_bake: cp.composite_rgba_bake,
        composite_rgba_qa_matte: cp.composite_rgba_qa_matte,
        present_alpha: cp.present_alpha,
        present_multiply: cp.present_multiply,
    }
}
