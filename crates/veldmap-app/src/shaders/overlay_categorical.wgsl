// Depth-less post-body categorical (`R8Uint` / `R16Uint`) raster overlay shader:
// - Shares `texture_2d<u32>` across 8-bit and 16-bit discrete class / QA bands
// - Exact nearest-neighbor `textureLoad(tile_tex, coord, 0).r` (never blending class IDs)
// - Sag-safe ellipsoidal horizon facing clip (`dot(in.normal, -in.world) <= 0.0`)
// - Exact nodata class discard and 256-entry linear-light RGBA palette lookup.

struct CategoricalPatchUniform {
    /// `(patch_origin_ecef_m - camera_eye_ecef_m) as f32` computed in f64 on CPU.
    offset_eye: vec3<f32>,
    /// Layer opacity multiplier in `[0, 1]`.
    opacity: f32,
    /// Carrier UV sub-rect `(u_offset, v_offset, u_scale, v_scale)`.
    uv_rect: vec4<f32>,
    /// Non-zero when `nodata_value` should be discarded as transparent.
    has_nodata: u32,
    /// Declared discrete nodata class value.
    nodata_value: u32,
    _pad0: u32,
    _pad1: u32,
};

@group(0) @binding(0) var<uniform> camera: CameraUniform;
@group(1) @binding(0) var<uniform> tile: CategoricalPatchUniform;
@group(2) @binding(0) var tile_tex: texture_2d<u32>;
@group(3) @binding(0) var<uniform> palette: PaletteUniform;

@fragment
fn fs_categorical(in: VsOut) -> @location(0) vec4<f32> {
    if dot(in.normal, -in.world) <= 0.0 {
        discard;
    }

    let sample_uv = tile.uv_rect.xy + in.uv * tile.uv_rect.zw;
    let class_id = load_nearest_u32(tile_tex, sample_uv);

    if tile.has_nodata != 0u && class_id == tile.nodata_value {
        discard;
    }

    var idx = class_id;
    if class_id >= 256u {
        // Deterministic non-zero slot hash for R16Uint class/QA values >= 256.
        idx = ((class_id * 2654435761u) >> 24u) % 255u + 1u;
    }
    let color = palette.entries[idx];
    let alpha = color.a * tile.opacity;
    if alpha <= 0.001 {
        discard;
    }
    return vec4<f32>(color.rgb, alpha);
}
