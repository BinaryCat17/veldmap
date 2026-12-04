//! GPU bind-group layouts, samplers, and render pipelines for
//! [`super::GlobeRenderer`], [`super::overlay::OverlayRenderer`], and
//! [`super::vector::VectorRenderer`].

mod scratch;

use super::bind_groups::TileBindGroupCache;
use super::mesh::TileVertex;
use super::overlay::{OverlayVertex, ReliefVertex};
use super::uniforms::{CameraUniform, PaletteUniform, UNIFORM_SLOT_COUNT, UniformSlot};
use super::vector_pack::{GpuRibbonSegment, GpuVectorVertex, GpuVertexColor};
use super::{
    COMPOSITE_WGSL, GLOBE_WGSL, OVERLAY_CATEGORICAL_WGSL, OVERLAY_RELIEF_WGSL,
    OVERLAY_SCIENTIFIC_U16_WGSL, OVERLAY_SCIENTIFIC_WGSL, OVERLAY_WGSL, VECTOR_WGSL,
    XYZ_OVERLAY_WGSL,
};

pub(super) use scratch::ScratchPipelines;
use scratch::create_scratch_pipelines;

fn wgsl_module(device: &wgpu::Device, label: &str, source: &str) -> wgpu::ShaderModule {
    device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(label),
        source: wgpu::ShaderSource::Wgsl(source.into()),
    })
}

fn pipeline_layout(
    device: &wgpu::Device,
    label: &str,
    bind_group_layouts: &[Option<&wgpu::BindGroupLayout>],
) -> wgpu::PipelineLayout {
    device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some(label),
        bind_group_layouts,
        immediate_size: 0,
    })
}

fn color_target(
    format: wgpu::TextureFormat,
    blend: Option<wgpu::BlendState>,
) -> Option<wgpu::ColorTargetState> {
    Some(wgpu::ColorTargetState {
        format,
        blend,
        write_mask: wgpu::ColorWrites::ALL,
    })
}

/// Shadow-calibrated linear-light Multiply blend state shared between direct
/// `relief_multiply` and `scratch_present_multiply`:
/// shader outputs `(factor * alpha, alpha)` -> hardware computes
/// `dst.rgb * (factor * alpha) + dst.rgb * (1 - alpha) = dst.rgb * mix(1, factor, alpha)`.
pub(super) const fn relief_multiply_blend_state() -> wgpu::BlendState {
    wgpu::BlendState {
        color: wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::Dst,
            dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
            operation: wgpu::BlendOperation::Add,
        },
        alpha: wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::Zero,
            dst_factor: wgpu::BlendFactor::One,
            operation: wgpu::BlendOperation::Add,
        },
    }
}

fn srgb_target(blend: wgpu::BlendState) -> Option<wgpu::ColorTargetState> {
    color_target(wgpu::TextureFormat::Rgba8UnormSrgb, Some(blend))
}

struct MeshPipelineSpec<'a> {
    label: &'a str,
    vertex_entry: &'a str,
    vertex_layout: wgpu::VertexBufferLayout<'static>,
    fragment_entry: &'a str,
    targets: &'a [Option<wgpu::ColorTargetState>],
    cull_mode: Option<wgpu::Face>,
    depth_stencil: Option<wgpu::DepthStencilState>,
}

struct MeshPipelineDesc<'a> {
    label: &'a str,
    vertex_entry: &'a str,
    buffers: &'a [Option<wgpu::VertexBufferLayout<'static>>],
    fragment_entry: &'a str,
    targets: &'a [Option<wgpu::ColorTargetState>],
    cull_mode: Option<wgpu::Face>,
    depth_stencil: Option<wgpu::DepthStencilState>,
}

fn create_mesh_pipeline(
    device: &wgpu::Device,
    shader: &wgpu::ShaderModule,
    layout: &wgpu::PipelineLayout,
    spec: MeshPipelineSpec<'_>,
) -> wgpu::RenderPipeline {
    let buffers = [Some(spec.vertex_layout)];
    create_mesh_pipeline_with_buffers(
        device,
        shader,
        layout,
        MeshPipelineDesc {
            label: spec.label,
            vertex_entry: spec.vertex_entry,
            buffers: &buffers,
            fragment_entry: spec.fragment_entry,
            targets: spec.targets,
            cull_mode: spec.cull_mode,
            depth_stencil: spec.depth_stencil,
        },
    )
}

fn create_mesh_pipeline_with_buffers(
    device: &wgpu::Device,
    shader: &wgpu::ShaderModule,
    layout: &wgpu::PipelineLayout,
    desc: MeshPipelineDesc<'_>,
) -> wgpu::RenderPipeline {
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(desc.label),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some(desc.vertex_entry),
            buffers: desc.buffers,
            compilation_options: wgpu::PipelineCompilationOptions::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some(desc.fragment_entry),
            targets: desc.targets,
            compilation_options: wgpu::PipelineCompilationOptions::default(),
        }),
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleList,
            cull_mode: desc.cull_mode,
            front_face: wgpu::FrontFace::Ccw,
            ..Default::default()
        },
        depth_stencil: desc.depth_stencil,
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    })
}

fn create_fullscreen_pipeline(
    device: &wgpu::Device,
    label: &str,
    layout: &wgpu::PipelineLayout,
    shader: &wgpu::ShaderModule,
    fragment_entry: &str,
    targets: &[Option<wgpu::ColorTargetState>],
) -> wgpu::RenderPipeline {
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some("vs_main"),
            buffers: &[],
            compilation_options: wgpu::PipelineCompilationOptions::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some(fragment_entry),
            targets,
            compilation_options: wgpu::PipelineCompilationOptions::default(),
        }),
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    })
}

/// Owned globe body (Pass 1), Pass-2 transparent XYZ overlay, and procedural
/// graticule (Pass 2) pipelines.
pub(super) struct BodyPipelines {
    pub(super) ellipsoid: wgpu::RenderPipeline,
    pub(super) textured: wgpu::RenderPipeline,
    pub(super) xyz_overlay: wgpu::RenderPipeline,
    pub(super) grid: wgpu::RenderPipeline,
}

/// Owned Pass-2 direct raster overlay render pipelines passed by reference into
/// [`super::overlay::OverlayRenderer::record_direct_layer`].
pub(super) struct OverlayPipelines {
    pub(super) display: wgpu::RenderPipeline,
    pub(super) scientific: wgpu::RenderPipeline,
    pub(super) scientific_u16: wgpu::RenderPipeline,
    pub(super) categorical: wgpu::RenderPipeline,
    pub(super) relief_alpha: wgpu::RenderPipeline,
    pub(super) relief_multiply: wgpu::RenderPipeline,
}

/// Owned Pass-2 vector render pipelines passed by reference into
/// [`super::vector::VectorRenderer::record_pass`].
pub(super) struct VectorPipelines {
    pub(super) fill: wgpu::RenderPipeline,
    pub(super) line: wgpu::RenderPipeline,
    pub(super) point: wgpu::RenderPipeline,
}

/// Owned 1:1 offscreen-to-swapchain composite bind-group layout, sampler, and
/// render pipeline.
pub(super) struct CompositePipelines {
    pub(super) layout: wgpu::BindGroupLayout,
    pub(super) sampler: wgpu::Sampler,
    pub(super) pipeline: wgpu::RenderPipeline,
}

pub(super) struct GlobePipelines {
    pub(super) layouts: SharedLayouts,
    pub(super) body: BodyPipelines,
    pub(super) overlay: OverlayPipelines,
    pub(super) scratch: ScratchPipelines,
    pub(super) vector: VectorPipelines,
    pub(super) composite: CompositePipelines,
}

pub(super) struct SharedLayouts {
    pub(super) camera_layout: wgpu::BindGroupLayout,
    pub(super) dynamic_uniform_layouts: [wgpu::BindGroupLayout; UNIFORM_SLOT_COUNT],
    pub(super) palette_uniform_layout: wgpu::BindGroupLayout,
}

impl SharedLayouts {
    pub(super) fn dynamic_uniform_layout(&self, slot: UniformSlot) -> &wgpu::BindGroupLayout {
        &self.dynamic_uniform_layouts[slot.index()]
    }
}

fn uniform_buffer_layout(
    device: &wgpu::Device,
    label: &str,
    min_size_bytes: usize,
    visibility: wgpu::ShaderStages,
    dynamic: bool,
) -> wgpu::BindGroupLayout {
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some(label),
        entries: &[wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: dynamic,
                min_binding_size: wgpu::BufferSize::new(min_size_bytes as u64),
            },
            count: None,
        }],
    })
}

pub(super) fn texture_2d_layout_entry(
    binding: u32,
    sample_type: wgpu::TextureSampleType,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type,
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}

fn non_filtering_texture_sampler_layout(
    device: &wgpu::Device,
    label: &str,
) -> wgpu::BindGroupLayout {
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some(label),
        entries: &[
            texture_2d_layout_entry(0, wgpu::TextureSampleType::Float { filterable: false }),
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::NonFiltering),
                count: None,
            },
        ],
    })
}

fn create_shared_layouts(device: &wgpu::Device) -> SharedLayouts {
    let vf = wgpu::ShaderStages::VERTEX_FRAGMENT;
    let camera_layout = uniform_buffer_layout(
        device,
        "globe camera bind group layout",
        std::mem::size_of::<CameraUniform>(),
        vf,
        false,
    );
    let dynamic_uniform_layouts = std::array::from_fn(|idx| {
        let slot = UniformSlot::ALL[idx];
        uniform_buffer_layout(device, slot.layout_label(), slot.binding_size(), vf, true)
    });
    let palette_uniform_layout = uniform_buffer_layout(
        device,
        "overlay palette LUT uniform layout",
        std::mem::size_of::<PaletteUniform>(),
        wgpu::ShaderStages::FRAGMENT,
        false,
    );

    SharedLayouts {
        camera_layout,
        dynamic_uniform_layouts,
        palette_uniform_layout,
    }
}

fn create_body_pipelines(
    device: &wgpu::Device,
    layouts: &SharedLayouts,
    rgba8_tile_layout: &wgpu::BindGroupLayout,
) -> BodyPipelines {
    let globe_shader = wgsl_module(device, "globe wgsl", GLOBE_WGSL);
    let tile_layout = layouts.dynamic_uniform_layout(UniformSlot::Tile);
    let untextured_pipeline_layout = pipeline_layout(
        device,
        "globe untextured pipeline layout",
        &[Some(&layouts.camera_layout), Some(tile_layout)],
    );
    let textured_pipeline_layout = pipeline_layout(
        device,
        "globe textured pipeline layout",
        &[
            Some(&layouts.camera_layout),
            Some(tile_layout),
            Some(rgba8_tile_layout),
        ],
    );

    let body_depth = || {
        Some(wgpu::DepthStencilState {
            format: wgpu::TextureFormat::Depth32Float,
            depth_write_enabled: Some(true),
            depth_compare: Some(wgpu::CompareFunction::GreaterEqual),
            stencil: wgpu::StencilState::default(),
            bias: wgpu::DepthBiasState::default(),
        })
    };
    let replace = [srgb_target(wgpu::BlendState::REPLACE)];
    let alpha = [srgb_target(wgpu::BlendState::ALPHA_BLENDING)];

    let ellipsoid = create_mesh_pipeline(
        device,
        &globe_shader,
        &untextured_pipeline_layout,
        MeshPipelineSpec {
            label: "globe body ellipsoid pipeline (Reverse-Z)",
            vertex_entry: "vs_main",
            vertex_layout: TileVertex::LAYOUT,
            fragment_entry: "fs_body_ellipsoid",
            targets: &replace,
            cull_mode: Some(wgpu::Face::Back),
            depth_stencil: body_depth(),
        },
    );
    let textured = create_mesh_pipeline(
        device,
        &globe_shader,
        &textured_pipeline_layout,
        MeshPipelineSpec {
            label: "globe body textured pipeline (Reverse-Z)",
            vertex_entry: "vs_main",
            vertex_layout: TileVertex::LAYOUT,
            fragment_entry: "fs_body_textured",
            targets: &replace,
            cull_mode: Some(wgpu::Face::Back),
            depth_stencil: body_depth(),
        },
    );

    // Post-body graticule runs inside the depth-less (`depth_stencil_attachment: None`)
    // color pass directly above draped raster overlays and vector layers.
    let grid = create_mesh_pipeline(
        device,
        &globe_shader,
        &untextured_pipeline_layout,
        MeshPipelineSpec {
            label: "globe post-overlay procedural graticule pipeline (depth-less)",
            vertex_entry: "vs_main",
            vertex_layout: TileVertex::LAYOUT,
            fragment_entry: "fs_grid",
            targets: &alpha,
            cull_mode: Some(wgpu::Face::Back),
            depth_stencil: None,
        },
    );

    // Pass-2 transparent WebMercator XYZ tile overlays: premultiplied alpha
    // blending over `Rgba8UnormSrgb`, depth-less, skirt-free `surface_indices`.
    let xyz_shader = wgsl_module(device, "xyz overlay wgsl", XYZ_OVERLAY_WGSL);
    let xyz_pipeline_layout = pipeline_layout(
        device,
        "xyz overlay pipeline layout",
        &[
            Some(&layouts.camera_layout),
            Some(layouts.dynamic_uniform_layout(UniformSlot::XyzOverlay)),
            Some(rgba8_tile_layout),
        ],
    );
    let premul_alpha = [srgb_target(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING)];
    let xyz_overlay = create_mesh_pipeline(
        device,
        &xyz_shader,
        &xyz_pipeline_layout,
        MeshPipelineSpec {
            label: "pass-2 transparent xyz overlay pipeline (depth-less, premul)",
            vertex_entry: "vs_main",
            vertex_layout: TileVertex::LAYOUT,
            fragment_entry: "fs_xyz_overlay",
            targets: &premul_alpha,
            cull_mode: Some(wgpu::Face::Back),
            depth_stencil: None,
        },
    );

    BodyPipelines {
        ellipsoid,
        textured,
        xyz_overlay,
        grid,
    }
}

fn create_overlay_track_pipeline(
    device: &wgpu::Device,
    shader_label: &str,
    shader_source: &str,
    layout_label: &str,
    bind_group_layouts: &[Option<&wgpu::BindGroupLayout>],
    pipeline_label: &'static str,
    fragment_entry: &'static str,
) -> wgpu::RenderPipeline {
    let shader = wgsl_module(device, shader_label, shader_source);
    let layout = pipeline_layout(device, layout_label, bind_group_layouts);
    let alpha = [srgb_target(wgpu::BlendState::ALPHA_BLENDING)];
    create_mesh_pipeline(
        device,
        &shader,
        &layout,
        MeshPipelineSpec {
            label: pipeline_label,
            vertex_entry: "vs_main",
            vertex_layout: OverlayVertex::LAYOUT,
            fragment_entry,
            targets: &alpha,
            cull_mode: Some(wgpu::Face::Back),
            depth_stencil: None,
        },
    )
}

fn create_overlay_pipelines(
    device: &wgpu::Device,
    layouts: &SharedLayouts,
    tile_bind_groups: &TileBindGroupCache,
) -> OverlayPipelines {
    let display_shader = wgsl_module(device, "overlay warp-mesh wgsl", OVERLAY_WGSL);
    let display_layout = pipeline_layout(
        device,
        "overlay warp-mesh pipeline layout",
        &[
            Some(&layouts.camera_layout),
            Some(layouts.dynamic_uniform_layout(UniformSlot::Overlay)),
            Some(tile_bind_groups.rgba8_layout()),
        ],
    );
    let alpha = [srgb_target(wgpu::BlendState::ALPHA_BLENDING)];
    let display = create_mesh_pipeline(
        device,
        &display_shader,
        &display_layout,
        MeshPipelineSpec {
            label: "overlay display warp-mesh pipeline (depth-less)",
            vertex_entry: "vs_main",
            vertex_layout: OverlayVertex::LAYOUT,
            fragment_entry: "fs_overlay",
            targets: &alpha,
            cull_mode: Some(wgpu::Face::Back),
            depth_stencil: None,
        },
    );
    let scientific = create_overlay_track_pipeline(
        device,
        "overlay scientific R32Float wgsl",
        OVERLAY_SCIENTIFIC_WGSL,
        "overlay scientific pipeline layout",
        &[
            Some(&layouts.camera_layout),
            Some(layouts.dynamic_uniform_layout(UniformSlot::Scientific)),
            Some(tile_bind_groups.r32f_layout()),
            Some(&layouts.palette_uniform_layout),
        ],
        "overlay scientific R32Float pipeline (depth-less)",
        "fs_scientific",
    );
    let scientific_u16 = create_overlay_track_pipeline(
        device,
        "overlay scientific R16Uint wgsl",
        OVERLAY_SCIENTIFIC_U16_WGSL,
        "overlay scientific R16Uint pipeline layout",
        &[
            Some(&layouts.camera_layout),
            Some(layouts.dynamic_uniform_layout(UniformSlot::Scientific)),
            Some(tile_bind_groups.uint_layout()),
            Some(&layouts.palette_uniform_layout),
        ],
        "overlay scientific R16Uint pipeline (depth-less)",
        "fs_scientific_u16",
    );
    let categorical = create_overlay_track_pipeline(
        device,
        "overlay categorical Uint wgsl",
        OVERLAY_CATEGORICAL_WGSL,
        "overlay categorical pipeline layout",
        &[
            Some(&layouts.camera_layout),
            Some(layouts.dynamic_uniform_layout(UniformSlot::Categorical)),
            Some(tile_bind_groups.uint_layout()),
            Some(&layouts.palette_uniform_layout),
        ],
        "overlay categorical Uint pipeline (depth-less)",
        "fs_categorical",
    );

    let relief_shader = wgsl_module(device, "overlay terrain relief wgsl", OVERLAY_RELIEF_WGSL);
    let relief_layout = pipeline_layout(
        device,
        "overlay terrain relief pipeline layout",
        &[
            Some(&layouts.camera_layout),
            Some(layouts.dynamic_uniform_layout(UniformSlot::Relief)),
            Some(tile_bind_groups.r32f_layout()),
            Some(&layouts.palette_uniform_layout),
        ],
    );
    let relief_alpha = create_mesh_pipeline(
        device,
        &relief_shader,
        &relief_layout,
        MeshPipelineSpec {
            label: "overlay terrain relief alpha pipeline (depth-less)",
            vertex_entry: "vs_relief",
            vertex_layout: ReliefVertex::LAYOUT,
            fragment_entry: "fs_relief",
            targets: &alpha,
            cull_mode: Some(wgpu::Face::Back),
            depth_stencil: None,
        },
    );
    let multiply_targets = [srgb_target(relief_multiply_blend_state())];
    let relief_multiply = create_mesh_pipeline(
        device,
        &relief_shader,
        &relief_layout,
        MeshPipelineSpec {
            label: "overlay terrain relief multiply pipeline (depth-less)",
            vertex_entry: "vs_relief",
            vertex_layout: ReliefVertex::LAYOUT,
            fragment_entry: "fs_relief",
            targets: &multiply_targets,
            cull_mode: Some(wgpu::Face::Back),
            depth_stencil: None,
        },
    );

    OverlayPipelines {
        display,
        scientific,
        scientific_u16,
        categorical,
        relief_alpha,
        relief_multiply,
    }
}

fn create_vector_pipelines(device: &wgpu::Device, layouts: &SharedLayouts) -> VectorPipelines {
    let vector_shader = wgsl_module(device, "vector draped wgsl", VECTOR_WGSL);
    let vector_pipeline_layout = pipeline_layout(
        device,
        "vector draped pipeline layout",
        &[
            Some(&layouts.camera_layout),
            Some(layouts.dynamic_uniform_layout(UniformSlot::Vector)),
        ],
    );
    let alpha = [srgb_target(wgpu::BlendState::ALPHA_BLENDING)];
    let fill_buffers = [Some(GpuVectorVertex::LAYOUT), Some(GpuVertexColor::LAYOUT)];
    let fill = create_mesh_pipeline_with_buffers(
        device,
        &vector_shader,
        &vector_pipeline_layout,
        MeshPipelineDesc {
            label: "vector polygon fill pipeline (depth-less)",
            vertex_entry: "vs_main",
            buffers: &fill_buffers,
            fragment_entry: "fs_vector",
            targets: &alpha,
            cull_mode: Some(wgpu::Face::Back),
            depth_stencil: None,
        },
    );
    let line = create_mesh_pipeline(
        device,
        &vector_shader,
        &vector_pipeline_layout,
        MeshPipelineSpec {
            label: "vector HiDPI ribbon stroke pipeline (depth-less)",
            vertex_entry: "vs_ribbon",
            vertex_layout: GpuRibbonSegment::INSTANCE_LAYOUT,
            fragment_entry: "fs_vector",
            targets: &alpha,
            cull_mode: None,
            depth_stencil: None,
        },
    );
    let point = create_mesh_pipeline(
        device,
        &vector_shader,
        &vector_pipeline_layout,
        MeshPipelineSpec {
            label: "vector instanced point marker pipeline (depth-less)",
            vertex_entry: "vs_point",
            vertex_layout: GpuVectorVertex::INSTANCE_LAYOUT,
            fragment_entry: "fs_vector",
            targets: &alpha,
            cull_mode: Some(wgpu::Face::Back),
            depth_stencil: None,
        },
    );
    VectorPipelines { fill, line, point }
}

fn create_composite_pipelines(
    device: &wgpu::Device,
    target_format: wgpu::TextureFormat,
) -> CompositePipelines {
    let composite_shader = wgsl_module(device, "composite wgsl", COMPOSITE_WGSL);
    let layout = non_filtering_texture_sampler_layout(device, "composite bind group layout");
    let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
        label: Some("composite nearest sampler"),
        mag_filter: wgpu::FilterMode::Nearest,
        min_filter: wgpu::FilterMode::Nearest,
        mipmap_filter: wgpu::MipmapFilterMode::Nearest,
        ..Default::default()
    });
    let composite_pipeline_layout =
        pipeline_layout(device, "composite pipeline layout", &[Some(&layout)]);
    let pipeline = create_fullscreen_pipeline(
        device,
        "composite pipeline",
        &composite_pipeline_layout,
        &composite_shader,
        "fs_main",
        &[color_target(target_format, Some(wgpu::BlendState::REPLACE))],
    );

    CompositePipelines {
        layout,
        sampler,
        pipeline,
    }
}

impl GlobePipelines {
    pub(super) fn new(
        device: &wgpu::Device,
        target_format: wgpu::TextureFormat,
        tile_bind_groups: &TileBindGroupCache,
    ) -> Self {
        let layouts = create_shared_layouts(device);
        let body = create_body_pipelines(device, &layouts, tile_bind_groups.rgba8_layout());
        let overlay = create_overlay_pipelines(device, &layouts, tile_bind_groups);
        let scratch = create_scratch_pipelines(device, &layouts, tile_bind_groups);
        let vector = create_vector_pipelines(device, &layouts);
        let composite = create_composite_pipelines(device, target_format);

        Self {
            layouts,
            body,
            overlay,
            scratch,
            vector,
            composite,
        }
    }
}
