// Shared exact nearest-neighbor `texture_2d<u32>` texel loader used by
// `overlay_categorical.wgsl` and `band_math_mask.wgsl`.

fn load_nearest_u32(tex: texture_2d<u32>, uv: vec2<f32>) -> u32 {
    let clamped_uv = clamp(uv, vec2<f32>(0.0, 0.0), vec2<f32>(1.0, 1.0));
    let dims = vec2<i32>(textureDimensions(tex, 0));
    let max_coord = max(dims - vec2<i32>(1, 1), vec2<i32>(0, 0));
    let coord = clamp(
        vec2<i32>(floor(clamped_uv * vec2<f32>(dims))),
        vec2<i32>(0, 0),
        max_coord,
    );
    return textureLoad(tex, coord, 0).r;
}
