// Depth-less post-body lossless scientific `R16Uint` raster overlay warp-mesh
// shader: exact parallel of `overlay_scientific.wgsl` sampling `texture_2d<u32>`
// via 8-tap nodata-aware trilinear filtering (`sample_trilinear_r16u`),
// canonical physical scaling `fma(raw_dn, scale, offset)`, live linear or
// `log10` dB stretch, and a 256-entry linear colormap LUT.

const SCIENTIFIC_STRETCH_LINEAR: u32 = 0u;
const SCIENTIFIC_STRETCH_LOG10_DB: u32 = 1u;

struct ScientificPatchUniform {
    /// `(patch_origin_ecef_m - camera_eye_ecef_m) as f32` computed in f64 on CPU.
    offset_eye: vec3<f32>,
    /// Layer opacity multiplier in `[0, 1]`.
    opacity: f32,
    /// Carrier UV sub-rect `(u_offset, v_offset, u_scale, v_scale)`.
    uv_rect: vec4<f32>,
    /// Canonical physical affine scale (`val * scale + offset`).
    scale: f32,
    /// Canonical physical affine offset (`val * scale + offset`).
    offset: f32,
    /// Stretch lower bound (physical units, or dB when `stretch_mode == 1u`).
    stretch_min: f32,
    /// Reciprocal stretch span `1.0 / (stretch_max - stretch_min)`.
    stretch_inv_range: f32,
    /// `0u` = linear stretch, `1u` = `10 * log10(max(physical, 1e-10))` dB stretch.
    stretch_mode: u32,
    /// Non-zero to reverse colormap direction.
    invert_colormap: u32,
    /// Number of uploaded mip levels (`>= 1`) on `tile_tex`.
    mip_count: u32,
    /// Active 16-bit unsigned nodata sentinel (`0..=65535`) or `0xFFFFFFFFu` when absent.
    nodata_u32: u32,
};

@group(0) @binding(0) var<uniform> camera: CameraUniform;
@group(1) @binding(0) var<uniform> tile: ScientificPatchUniform;
@group(2) @binding(0) var tile_tex: texture_2d<u32>;
@group(3) @binding(0) var<uniform> palette: PaletteUniform;

@fragment
fn fs_scientific_u16(in: VsOut) -> @location(0) vec4<f32> {
    // Evaluate derivatives in uniform control flow strictly BEFORE horizon discard.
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
    let raw_val = sample.x;
    let valid_cov = sample.y;

    // Discard fragments with < 50% valid coverage (exact texel boundary at lod == 0).
    if valid_cov < 0.5 {
        discard;
    }

    let physical = fma(raw_val, tile.scale, tile.offset);
    if !is_finite_f32(physical) {
        discard;
    }
    var mapped = physical;
    if tile.stretch_mode == SCIENTIFIC_STRETCH_LOG10_DB {
        let safe_pos = max(physical, 1e-10);
        mapped = log2(safe_pos) * 3.010299956639812;
    }

    let lut_color = sample_palette_lut_inverted(
        (mapped - tile.stretch_min) * tile.stretch_inv_range,
        tile.invert_colormap,
    );

    let alpha = lut_color.a * tile.opacity;
    if alpha <= 0.001 {
        discard;
    }
    return vec4<f32>(lut_color.rgb, alpha);
}
