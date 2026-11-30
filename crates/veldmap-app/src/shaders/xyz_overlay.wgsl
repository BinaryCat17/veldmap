// Pass-2 transparent WebMercator XYZ tile overlay shader:
// - Reuses per-tile CPU f64 RTC `TileVertex` buffers and `surface_indices`
//   (no downward skirts, preventing overlapping alpha seams at tile edges).
// - Samples premultiplied-alpha sRGB textures strictly BEFORE horizon
//   `discard` to preserve uniform control flow for mip-level derivatives.
// - Outputs `(color.rgb * opacity, color.a * opacity)` for hardware
//   `PREMULTIPLIED_ALPHA_BLENDING` on `Rgba8UnormSrgb`.

struct XyzOverlayUniform {
    /// `(tile_origin_ecef_m - camera_eye_ecef_m) as f32` computed in f64 on CPU.
    offset_eye: vec3<f32>,
    /// Layer opacity in `[0.0, 1.0]`.
    opacity: f32,
    /// Ancestor UV sub-rect: `(u_offset, v_offset, u_scale, v_scale)`.
    uv_rect: vec4<f32>,
};

@group(0) @binding(0) var<uniform> camera: CameraUniform;
@group(1) @binding(0) var<uniform> tile: XyzOverlayUniform;
@group(2) @binding(0) var tile_tex: texture_2d<f32>;
@group(2) @binding(1) var tile_sampler: sampler;

struct VsOut {
    @builtin(position) clip: vec4<f32>,
    /// Position relative to camera eye (`P - E`, metres).
    @location(0) world: vec3<f32>,
    /// Outward WGS84 ellipsoidal normal `N_ellipsoid(P)`.
    @location(1) normal: vec3<f32>,
    /// Tile-local texture coordinates in `[0, 1]^2`.
    @location(2) uv: vec2<f32>,
};

@vertex
fn vs_main(
    @location(0) rel_pos: vec3<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) uv: vec2<f32>,
    @location(3) _grid_rel: vec2<f32>,
) -> VsOut {
    var out: VsOut;
    let rel = tile.offset_eye + rel_pos;
    out.clip = camera.view_proj * vec4<f32>(rel, 1.0);
    out.world = rel;
    out.normal = normal;
    out.uv = uv;
    return out;
}

/// Ellipsoidal horizon facing cosine: `dot(N_ellipsoid(P), normalize(E - P))`.
fn horizon_facing(in: VsOut) -> f32 {
    let to_eye = normalize(-in.world);
    return dot(normalize(in.normal), to_eye);
}

@fragment
fn fs_xyz_overlay(in: VsOut) -> @location(0) vec4<f32> {
    // Sample strictly BEFORE horizon `discard` to preserve uniform control flow
    // for hardware mipmap derivatives across Vulkan/DX12/Metal.
    let sample_uv = tile.uv_rect.xy + in.uv * tile.uv_rect.zw;
    let color = textureSample(tile_tex, tile_sampler, sample_uv);
    if horizon_facing(in) <= 0.0 {
        discard;
    }
    let op = clamp(tile.opacity, 0.0, 1.0);
    let alpha = color.a * op;
    if alpha <= 0.0001 {
        discard;
    }
    return vec4<f32>(color.rgb * op, alpha);
}
