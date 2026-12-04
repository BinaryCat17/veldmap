// Multi-Render-Target (MRT, 2..=4 `R32Float` scratch attachments) warp-mesh
// rasterizer for co-grid lossless `R16Uint` optical Band Math bands sharing
// one `Frame` and patch mesh list.
//
// Packs all 4 input `texture_2d<u32>` band textures into `@group(2)`
// (`@binding(0..3)`) to stay strictly within `max_bind_groups == 4` and
// `max_color_attachments == 4`. Emits runtime quiet-NaN per invalid channel so
// one band's nodata never discards sibling bands written in the same MRT pass.

struct ScratchMrtPatchUniform {
    offset_eye: vec3<f32>,
    nan_bits: u32,
    uv_rects: array<vec4<f32>, 4>,
    scale_offsets: array<vec4<f32>, 4>,
    mip_counts: vec4<u32>,
    nodata_values: vec4<u32>,
};

@group(0) @binding(0) var<uniform> camera: CameraUniform;
@group(1) @binding(0) var<uniform> tile: ScratchMrtPatchUniform;
@group(2) @binding(0) var tex0: texture_2d<u32>;
@group(2) @binding(1) var tex1: texture_2d<u32>;
@group(2) @binding(2) var tex2: texture_2d<u32>;
@group(2) @binding(3) var tex3: texture_2d<u32>;

fn eval_band_phys_u16(
    tex: texture_2d<u32>,
    base_uv: vec2<f32>,
    base_duv_dx: vec2<f32>,
    base_duv_dy: vec2<f32>,
    uv_rect: vec4<f32>,
    scale_offset: vec4<f32>,
    mip_count: u32,
    nodata_u32: u32,
    qnan: f32,
) -> f32 {
    let uv = uv_rect.xy + base_uv * uv_rect.zw;
    let sample = sample_trilinear_r16u(
        tex,
        uv,
        base_duv_dx * uv_rect.zw,
        base_duv_dy * uv_rect.zw,
        mip_count,
        nodata_u32,
    );
    if sample.y < 0.5 {
        return qnan;
    }
    let physical = fma(sample.x, scale_offset.x, scale_offset.y);
    return select(qnan, physical, is_finite_f32(physical));
}

struct MrtOut2 {
    @location(0) b0: f32,
    @location(1) b1: f32,
};

@fragment
fn fs_band_mrt2_u16(in: VsOut) -> MrtOut2 {
    let duv_dx = dpdx(in.uv);
    let duv_dy = dpdy(in.uv);
    if dot(in.normal, -in.world) <= 0.0 {
        discard;
    }
    let qnan = bitcast<f32>(tile.nan_bits);
    let v0 = eval_band_phys_u16(tex0, in.uv, duv_dx, duv_dy, tile.uv_rects[0], tile.scale_offsets[0], tile.mip_counts.x, tile.nodata_values.x, qnan);
    let v1 = eval_band_phys_u16(tex1, in.uv, duv_dx, duv_dy, tile.uv_rects[1], tile.scale_offsets[1], tile.mip_counts.y, tile.nodata_values.y, qnan);
    return MrtOut2(v0, v1);
}

struct MrtOut3 {
    @location(0) b0: f32,
    @location(1) b1: f32,
    @location(2) b2: f32,
};

@fragment
fn fs_band_mrt3_u16(in: VsOut) -> MrtOut3 {
    let duv_dx = dpdx(in.uv);
    let duv_dy = dpdy(in.uv);
    if dot(in.normal, -in.world) <= 0.0 {
        discard;
    }
    let qnan = bitcast<f32>(tile.nan_bits);
    let v0 = eval_band_phys_u16(tex0, in.uv, duv_dx, duv_dy, tile.uv_rects[0], tile.scale_offsets[0], tile.mip_counts.x, tile.nodata_values.x, qnan);
    let v1 = eval_band_phys_u16(tex1, in.uv, duv_dx, duv_dy, tile.uv_rects[1], tile.scale_offsets[1], tile.mip_counts.y, tile.nodata_values.y, qnan);
    let v2 = eval_band_phys_u16(tex2, in.uv, duv_dx, duv_dy, tile.uv_rects[2], tile.scale_offsets[2], tile.mip_counts.z, tile.nodata_values.z, qnan);
    return MrtOut3(v0, v1, v2);
}

struct MrtOut4 {
    @location(0) b0: f32,
    @location(1) b1: f32,
    @location(2) b2: f32,
    @location(3) b3: f32,
};

@fragment
fn fs_band_mrt4_u16(in: VsOut) -> MrtOut4 {
    let duv_dx = dpdx(in.uv);
    let duv_dy = dpdy(in.uv);
    if dot(in.normal, -in.world) <= 0.0 {
        discard;
    }
    let qnan = bitcast<f32>(tile.nan_bits);
    let v0 = eval_band_phys_u16(tex0, in.uv, duv_dx, duv_dy, tile.uv_rects[0], tile.scale_offsets[0], tile.mip_counts.x, tile.nodata_values.x, qnan);
    let v1 = eval_band_phys_u16(tex1, in.uv, duv_dx, duv_dy, tile.uv_rects[1], tile.scale_offsets[1], tile.mip_counts.y, tile.nodata_values.y, qnan);
    let v2 = eval_band_phys_u16(tex2, in.uv, duv_dx, duv_dy, tile.uv_rects[2], tile.scale_offsets[2], tile.mip_counts.z, tile.nodata_values.z, qnan);
    let v3 = eval_band_phys_u16(tex3, in.uv, duv_dx, duv_dy, tile.uv_rects[3], tile.scale_offsets[3], tile.mip_counts.w, tile.nodata_values.w, qnan);
    return MrtOut4(v0, v1, v2, v3);
}
