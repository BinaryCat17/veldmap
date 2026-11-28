// Nearest-neighbor `R8Uint` QA / Sentinel-2 `SCL` warp-mesh rasterizer writing
// into a dedicated viewport-sized `R8Uint` scratch target (`blend: None`,
// cleared to `255u` uncovered sentinel).

@group(0) @binding(0) var<uniform> camera: CameraUniform;
@group(1) @binding(0) var<uniform> tile: ScratchSinglePatchUniform;
@group(2) @binding(0) var mask_tex: texture_2d<u32>;

@fragment
fn fs_mask_u8(in: VsOut) -> @location(0) u32 {
    if dot(in.normal, -in.world) <= 0.0 {
        discard;
    }

    let sample_uv = tile.uv_rect.xy + in.uv * tile.uv_rect.zw;
    let class_id = load_nearest_u32(mask_tex, sample_uv);
    if tile.has_nodata != 0u && class_id == tile.nodata_value {
        discard;
    }

    // Reserve `255u` strictly as the uncovered scratch sentinel.
    return min(class_id, 254u);
}
