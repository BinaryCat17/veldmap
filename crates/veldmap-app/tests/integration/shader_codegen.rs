//! CPU-only `naga` WGSL validation, auto-discovered uniform struct layout
//! parity checks, static pipeline resource limit assertions (`@group < 4` for
//! `wgpu::Limits::default()`, fragment `@location < 4` for the 4-slot
//! `ScratchTargetPool`), and SPIR-V / HLSL / MSL codegen tests
//! (pinned to `wgpu` 30's `naga` 30).

use std::collections::HashSet;

use naga::back::{hlsl, msl, spv};
use naga::proc::Layouter;
use naga::valid::{Capabilities, ValidationFlags, Validator};
use veldmap_app::render::{ALL_SHADERS, UNIFORM_LAYOUT_SPECS, UniformLayoutSpec};

fn parse_and_validate(name: &str, wgsl_source: &str) -> (naga::Module, naga::valid::ModuleInfo) {
    let module = naga::front::wgsl::parse_str(wgsl_source).unwrap_or_else(|err| {
        panic!(
            "{name}: WGSL parse failed:\n{}",
            err.emit_to_string(wgsl_source)
        )
    });
    let info = Validator::new(ValidationFlags::all(), Capabilities::empty())
        .validate(&module)
        .unwrap_or_else(|err| panic!("{name}: naga validation failed:\n{err:?}"));
    (module, info)
}

fn layout_spec(wgsl_name: &str) -> &'static UniformLayoutSpec {
    UNIFORM_LAYOUT_SPECS
        .iter()
        .find(|spec| spec.wgsl_name == wgsl_name)
        .unwrap_or_else(|| panic!("missing Rust UniformLayoutSpec for `{wgsl_name}`"))
}

fn assert_struct_layout(module: &naga::Module, spec: &UniformLayoutSpec) {
    let struct_name = spec.wgsl_name;
    let mut layouter = Layouter::default();
    layouter
        .update(module.to_ctx())
        .expect("naga layouter update");
    let (handle, ty) = module
        .types
        .iter()
        .find(|(_, t)| t.name.as_deref() == Some(struct_name))
        .unwrap_or_else(|| panic!("WGSL struct `{struct_name}` not found"));
    assert_eq!(
        layouter[handle].size as usize, spec.size,
        "WGSL struct `{struct_name}` size mismatch"
    );
    let naga::TypeInner::Struct { members, .. } = &ty.inner else {
        panic!("`{struct_name}` is not a WGSL struct");
    };
    for &(field, expected_offset) in spec.fields {
        let member = members
            .iter()
            .find(|m| m.name.as_deref() == Some(field))
            .unwrap_or_else(|| panic!("field `{struct_name}.{field}` not found"));
        assert_eq!(
            member.offset as usize, expected_offset,
            "field `{struct_name}.{field}` offset mismatch"
        );
    }
}

fn assert_pipeline_resource_limits(name: &str, module: &naga::Module) {
    // 1. `wgpu::Limits::default()` caps `max_bind_groups == 4` => every `@group(g)` must satisfy `g < 4`.
    for (_, global) in module.global_variables.iter() {
        if let Some(binding) = &global.binding {
            assert!(
                binding.group < 4,
                "{name}: global `{:?}` uses @group({}) >= 4 (exceeds wgpu::Limits::default().max_bind_groups)",
                global.name,
                binding.group
            );
        }
    }

    // 2. `ScratchTargetPool` allocates at most 4 MRT color attachments (`R32Float`) for VRAM
    //    budget predictability => every fragment output `@location(l)` must satisfy `l < 4`.
    for ep in &module.entry_points {
        if ep.stage != naga::ShaderStage::Fragment {
            continue;
        }
        let Some(result) = &ep.function.result else {
            continue;
        };
        if let Some(naga::Binding::Location { location, .. }) = result.binding {
            assert!(
                location < 4,
                "{name}::{}: fragment output @location({location}) >= 4 (exceeds 4-slot ScratchTargetPool MRT budget)",
                ep.name
            );
        } else if let naga::TypeInner::Struct { members, .. } = &module.types[result.ty].inner {
            for member in members {
                if let Some(naga::Binding::Location { location, .. }) = member.binding {
                    assert!(
                        location < 4,
                        "{name}::{}: fragment struct member `{:?}` @location({location}) >= 4 (exceeds 4-slot ScratchTargetPool MRT budget)",
                        ep.name,
                        member.name
                    );
                }
            }
        }
    }
}

fn validate_and_compile_all_backends(name: &str, wgsl_source: &str) -> naga::Module {
    let (module, info) = parse_and_validate(name, wgsl_source);

    // 1. SPIR-V (Vulkan)
    let spv_opts = spv::Options {
        lang_version: (1, 3),
        flags: spv::WriterFlags::ADJUST_COORDINATE_SPACE | spv::WriterFlags::CLAMP_FRAG_DEPTH,
        ..Default::default()
    };
    let spv_words = spv::write_vec(&module, &info, &spv_opts, None)
        .unwrap_or_else(|err| panic!("{name}: SPIR-V codegen failed: {err:?}"));
    assert!(
        spv_words.len() > 16,
        "{name}: SPIR-V output unexpectedly tiny ({} words)",
        spv_words.len()
    );

    // 2. HLSL (DirectX 12, Shader Model 5.1)
    let hlsl_opts = hlsl::Options {
        shader_model: hlsl::ShaderModel::V5_1,
        ..Default::default()
    };
    let hlsl_pipeline_opts = hlsl::PipelineOptions::default();
    let mut hlsl_out = String::new();
    let mut hlsl_writer = hlsl::Writer::new(&mut hlsl_out, &hlsl_opts, &hlsl_pipeline_opts);
    hlsl_writer
        .write(&module, &info, None)
        .unwrap_or_else(|err| panic!("{name}: HLSL codegen failed: {err:?}"));
    assert!(
        !hlsl_out.is_empty(),
        "{name}: HLSL codegen produced empty output"
    );

    // 3. MSL (Metal 2.1)
    let msl_opts = msl::Options {
        lang_version: (2, 1),
        ..Default::default()
    };
    let mut msl_out = String::new();
    let mut msl_writer = msl::Writer::new(&mut msl_out);
    msl_writer
        .write(&module, &info, &msl_opts, &msl::PipelineOptions::default())
        .unwrap_or_else(|err| panic!("{name}: MSL codegen failed: {err:?}"));
    assert!(
        !msl_out.is_empty(),
        "{name}: MSL codegen produced empty output"
    );
    module
}

#[test]
fn all_wgsl_shaders_compile_and_match_rust_uniform_layouts() {
    let mut verified = HashSet::new();

    for &(name, source) in ALL_SHADERS {
        let module = validate_and_compile_all_backends(name, source);
        assert_pipeline_resource_limits(name, &module);

        // Auto-discover every `var<uniform>` global and verify its WGSL struct
        // size & field offsets against Rust's single-source `define_uniforms!`.
        for (_, global) in module.global_variables.iter() {
            if global.space != naga::AddressSpace::Uniform {
                continue;
            }
            let ty_name = module.types[global.ty].name.as_deref().unwrap_or_else(|| {
                panic!(
                    "{name}: anonymous uniform type on global `{:?}`",
                    global.name
                )
            });
            assert_struct_layout(&module, layout_spec(ty_name));
            verified.insert(ty_name.to_owned());
        }
    }

    for spec in UNIFORM_LAYOUT_SPECS {
        assert!(
            verified.contains(spec.wgsl_name),
            "UniformLayoutSpec `{}` was not verified against any WGSL shader in ALL_SHADERS",
            spec.wgsl_name
        );
    }
}
