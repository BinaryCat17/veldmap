// Single-band lossless `R16Uint` physical-value warp-mesh rasterizer writing
// into a viewport-sized `R32Float` scratch target (`blend: None`).
//
// Evaluates 8-tap nodata-aware trilinear `textureLoad` on `texture_2d<u32>`
// (mip LOD computed in uniform control flow before horizon `discard`), scales
// into canonical `fma(dn, scale, offset)` physical units, and discards
// nodata/non-finite fragments so uncovered pixels keep their quiet-NaN
// sentinel while valid `0.0` reflectance is preserved intact.

struct ScratchBandPatchUniform {
    offset_eye: vec3<f32>,
    scale: f32,
    uv_rect: vec4<f32>,
    offset: f32,
    mip_count: u32,
    nodata_u32: u32,
    _pad1: u32,
};

@group(0) @binding(0) var<uniform> camera: CameraUniform;
@group(1) @binding(0) var<uniform> tile: ScratchBandPatchUniform;
@group(2) @binding(0) var tile_tex: texture_2d<u32>;

@fragment
fn fs_band_single_u16(in: VsOut) -> @location(0) f32 {
    // Evaluate UV scaling and derivatives in uniform control flow strictly
    // BEFORE horizon discard.
    let sample_uv = tile.uv_rect.xy + in.uv * tile.uv_rect.zw;
    let duv_dx = dpdx(sample_uv);
    let duv_dy = dpdy(sample_uv);

    if dot(in.normal, -in.world) <= 0.0 {
        discard;
    }

    let sample = sample_trilinear_r16u(
        tile_tex,
        sample_uv,
        duv_dx,
        duv_dy,
        tile.mip_count,
        tile.nodata_u32,
    );
    if sample.y < 0.5 {
        discard;
    }

    let physical = fma(sample.x, tile.scale, tile.offset);
    if !is_finite_f32(physical) {
        discard;
    }
    return physical;
}
