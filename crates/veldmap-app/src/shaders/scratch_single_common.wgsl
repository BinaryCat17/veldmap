// Shared single-patch scratch uniform layout used by `band_math_scratch.wgsl`
// and `band_math_mask.wgsl` (48 bytes, 16-byte aligned).

struct ScratchSinglePatchUniform {
    offset_eye: vec3<f32>,
    scale: f32,
    uv_rect: vec4<f32>,
    offset: f32,
    mip_count: u32,
    has_nodata: u32,
    nodata_value: u32,
};
