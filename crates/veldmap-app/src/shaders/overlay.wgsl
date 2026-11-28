// Depth-less post-body WGS84 raster overlay warp-mesh shader:
// - Per-cell CPU f64 RTC vertex transforms (`offset_eye + rel_pos`)
// - Sag-safe ellipsoidal horizon facing clip (`dot(in.normal, -in.world) <= 0.0`)
//   matching `globe.wgsl::fs_grid`, guaranteeing zero holes beneath the nadir
//   camera at 2 m altitude even on coarse/global cells while clipping back-hemisphere
//   limb fragments
// - Uniform-flow `textureSample` strictly before any fragment `discard`
// - Alpha-blended sRGB display overlays over the opaque globe body.

struct OverlayPatchUniform {
    /// `(patch_origin_ecef_m - camera_eye_ecef_m) as f32` computed in f64 on CPU.
    offset_eye: vec3<f32>,
    /// Layer opacity multiplier in `[0, 1]`.
    opacity: f32,
    /// Carrier UV sub-rect `(u_offset, v_offset, u_scale, v_scale)`.
    uv_rect: vec4<f32>,
};

@group(0) @binding(0) var<uniform> camera: CameraUniform;
@group(1) @binding(0) var<uniform> tile: OverlayPatchUniform;
@group(2) @binding(0) var tile_tex: texture_2d<f32>;
@group(2) @binding(1) var tile_sampler: sampler;

@fragment
fn fs_overlay(in: VsOut) -> @location(0) vec4<f32> {
    // Evaluate texture sampling in uniform control flow strictly before any
    // horizon or transparency `discard`.
    let sample_uv = tile.uv_rect.xy + in.uv * tile.uv_rect.zw;
    let color = textureSample(tile_tex, tile_sampler, sample_uv);

    if dot(in.normal, -in.world) <= 0.0 {
        discard;
    }

    let alpha = color.a * tile.opacity;
    if alpha <= 0.001 {
        discard;
    }
    return vec4<f32>(color.rgb, alpha);
}
