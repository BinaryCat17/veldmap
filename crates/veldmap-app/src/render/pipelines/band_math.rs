//! Band Math & dual-epoch temporal scratch-clear, single-band/MRT float
//! scratch, `R8Uint` mask scratch, non-overlapping Epoch A scalar reduce,
//! `Rgba8UnormSrgb` scratch bake, and fullscreen composite pipelines.

use super::super::bind_groups::TileBindGroupCache;
use super::super::overlay::OverlayVertex;
use super::super::uniforms::{ScratchClearUniform, UniformSlot};
use super::super::{
    BAND_MATH_COMPOSITE_WGSL, BAND_MATH_MASK_WGSL, BAND_MATH_REDUCE_WGSL,
    BAND_MATH_SCRATCH_MRT_WGSL, BAND_MATH_SCRATCH_WGSL, SCRATCH_NAN_FILL_WGSL,
};
use super::{
    MeshPipelineSpec, SharedLayouts, color_target, create_fullscreen_pipeline,
    create_mesh_pipeline, pipeline_layout, relief_multiply_blend_state, srgb_target,
    texture_2d_layout_entry, uniform_buffer_layout, wgsl_module,
};

/// Owned Band Math & dual-epoch temporal scratch-clear, single-band/MRT float
/// scratch, `R8Uint` mask scratch, non-overlapping Epoch A scalar reduce,
/// `Rgba8UnormSrgb` scratch bake, direct-display scratch, and fullscreen
/// composite pipelines.
pub(in crate::render) struct BandMathPipelines {
    pub(in crate::render) clear_layout: wgpu::BindGroupLayout,
    clear: [wgpu::RenderPipeline; 4],
    pub(in crate::render) band_single: wgpu::RenderPipeline,
    band_mrt: [wgpu::RenderPipeline; 3], // 2, 3, 4 attachments
    pub(in crate::render) mask_u8: wgpu::RenderPipeline,
    /// `blend: None` Display pipeline targeting `Rgba8UnormSrgb` scratch slots
    /// for 0%-bleed-through dual-epoch Display RGB cross-fade.
    pub(in crate::render) display_scratch: wgpu::RenderPipeline,
    /// `blend: None` analytical Relief pipeline targeting `rgba_scratch[0]`
    /// (`Rgba8UnormSrgb`) for crack-free, double-multiply-free `DemMosaic`
    /// geocell compositing.
    pub(in crate::render) relief_scratch: wgpu::RenderPipeline,
    pub(in crate::render) reduce_scratch_layout: wgpu::BindGroupLayout,
    pub(in crate::render) reduce: wgpu::RenderPipeline,
    pub(in crate::render) composite_scratch_layout: wgpu::BindGroupLayout,
    pub(in crate::render) rgba_scratch_layout: wgpu::BindGroupLayout,
    pub(in crate::render) composite: wgpu::RenderPipeline,
    /// Shadow-calibrated linear-light Multiply variant of [`Self::composite`]
    /// for draping `DemMosaic` hillshades from `rgba_scratch[0]`.
    pub(in crate::render) composite_multiply: wgpu::RenderPipeline,
    /// `blend: None` variant of [`Self::composite`] for baking Epoch A's
    /// 3-band RGB composite into `rgba_scratch[0]`.
    pub(in crate::render) composite_rgba_bake: wgpu::RenderPipeline,
}

impl BandMathPipelines {
    pub(in crate::render) fn clear_for_count(&self, count: usize) -> &wgpu::RenderPipeline {
        &self.clear[count.clamp(1, 4) - 1]
    }

    pub(in crate::render) fn mrt_for_count(&self, count: usize) -> &wgpu::RenderPipeline {
        &self.band_mrt[count.clamp(2, 4) - 2]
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

fn create_scratch_band_pipelines(
    device: &wgpu::Device,
    layouts: &SharedLayouts,
    tile_bind_groups: &TileBindGroupCache,
    r32f_target: &Option<wgpu::ColorTargetState>,
) -> (wgpu::RenderPipeline, [wgpu::RenderPipeline; 3]) {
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
            Some(layouts.dynamic_uniform_layout(UniformSlot::ScratchSingle)),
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
    (band_single, band_mrt)
}

fn create_mask_pipeline(
    device: &wgpu::Device,
    layouts: &SharedLayouts,
    tile_bind_groups: &TileBindGroupCache,
) -> wgpu::RenderPipeline {
    let mask_shader = wgsl_module(
        device,
        "band-math R8Uint SCL mask scratch wgsl",
        BAND_MATH_MASK_WGSL,
    );
    let mask_layout = pipeline_layout(
        device,
        "band-math R8Uint mask pipeline layout",
        &[
            Some(&layouts.camera_layout),
            Some(layouts.dynamic_uniform_layout(UniformSlot::ScratchSingle)),
            Some(tile_bind_groups.uint_layout()),
        ],
    );
    create_scratch_warp_pipeline(
        device,
        "band-math R8Uint SCL mask scratch pipeline",
        &mask_layout,
        &mask_shader,
        "fs_mask_u8",
        &[color_target(wgpu::TextureFormat::R8Uint, None)],
    )
}

fn create_reduce_pipeline(
    device: &wgpu::Device,
    layouts: &SharedLayouts,
    r32f_target: &Option<wgpu::ColorTargetState>,
) -> (wgpu::BindGroupLayout, wgpu::RenderPipeline) {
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
    (reduce_scratch_layout, reduce)
}

struct CompositePipelinesSet {
    composite_scratch_layout: wgpu::BindGroupLayout,
    rgba_scratch_layout: wgpu::BindGroupLayout,
    composite: wgpu::RenderPipeline,
    composite_multiply: wgpu::RenderPipeline,
    composite_rgba_bake: wgpu::RenderPipeline,
}

fn create_band_math_composite_pipelines(
    device: &wgpu::Device,
    layouts: &SharedLayouts,
) -> CompositePipelinesSet {
    let composite_entries: [wgpu::BindGroupLayoutEntry; 5] = std::array::from_fn(|binding| {
        let sample_type = if binding < 4 {
            wgpu::TextureSampleType::Float { filterable: false }
        } else {
            wgpu::TextureSampleType::Uint
        };
        texture_2d_layout_entry(binding as u32, sample_type)
    });
    let composite_scratch_layout =
        device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("band-math composite scratch textures layout"),
            entries: &composite_entries,
        });

    let rgba_entries: [wgpu::BindGroupLayoutEntry; 2] = [
        texture_2d_layout_entry(0, wgpu::TextureSampleType::Float { filterable: false }),
        texture_2d_layout_entry(1, wgpu::TextureSampleType::Float { filterable: false }),
    ];
    let rgba_scratch_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("band-math rgba scratch textures layout (@group(3))"),
        entries: &rgba_entries,
    });

    let composite_shader = wgsl_module(
        device,
        "band-math fullscreen composite wgsl",
        BAND_MATH_COMPOSITE_WGSL,
    );
    let composite_pipeline_layout = pipeline_layout(
        device,
        "band-math fullscreen composite pipeline layout",
        &[
            Some(&composite_scratch_layout),
            Some(layouts.dynamic_uniform_layout(UniformSlot::BandMathComposite)),
            Some(&layouts.palette_uniform_layout),
            Some(&rgba_scratch_layout),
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
    let composite_multiply = create_fullscreen_pipeline(
        device,
        "band-math fullscreen composite multiply pipeline (depth-less)",
        &composite_pipeline_layout,
        &composite_shader,
        "fs_composite",
        &[srgb_target(relief_multiply_blend_state())],
    );
    let composite_rgba_bake = create_fullscreen_pipeline(
        device,
        "band-math fullscreen RGB scratch bake pipeline (blend: None)",
        &composite_pipeline_layout,
        &composite_shader,
        "fs_composite",
        &[color_target(wgpu::TextureFormat::Rgba8UnormSrgb, None)],
    );
    CompositePipelinesSet {
        composite_scratch_layout,
        rgba_scratch_layout,
        composite,
        composite_multiply,
        composite_rgba_bake,
    }
}

pub(super) fn create_band_math_pipelines(
    device: &wgpu::Device,
    layouts: &SharedLayouts,
    tile_bind_groups: &TileBindGroupCache,
    display_scratch: wgpu::RenderPipeline,
    relief_scratch: wgpu::RenderPipeline,
) -> BandMathPipelines {
    let r32f_target = color_target(wgpu::TextureFormat::R32Float, None);
    let (clear_layout, clear) = create_nan_clear_pipelines(device, &r32f_target);
    let (band_single, band_mrt) =
        create_scratch_band_pipelines(device, layouts, tile_bind_groups, &r32f_target);
    let mask_u8 = create_mask_pipeline(device, layouts, tile_bind_groups);
    let (reduce_scratch_layout, reduce) = create_reduce_pipeline(device, layouts, &r32f_target);
    let comp = create_band_math_composite_pipelines(device, layouts);

    BandMathPipelines {
        clear_layout,
        clear,
        band_single,
        band_mrt,
        mask_u8,
        display_scratch,
        relief_scratch,
        reduce_scratch_layout,
        reduce,
        composite_scratch_layout: comp.composite_scratch_layout,
        rgba_scratch_layout: comp.rgba_scratch_layout,
        composite: comp.composite,
        composite_multiply: comp.composite_multiply,
        composite_rgba_bake: comp.composite_rgba_bake,
    }
}
