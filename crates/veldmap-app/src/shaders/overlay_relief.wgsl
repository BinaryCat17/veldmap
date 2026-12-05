// Depth-less post-body analytical terrain relief (`R32Float`, `gutter = 1`
// 1-mip or `gutter = 0` fallback) warp-mesh shader:
// - 56 B vertex layout carrying per-vertex contravariant 3D ECEF dual tangent
//   vectors `[T^x, T^y] = J_base (J_base^T J_base)^(-1)` (`base-px / m`),
//   invariant across clipped edges and carrier LOD upgrades.
// - Seam-continuous `±0.5`-texel bilinear finite differences at mip 0 scaled by
//   `2^(-carrier_level)` with strict `NaN`-free purity checks and one-sided
//   boundary fallback.
// - Analytical Hillshade (Normal alpha or linear-light shadow-calibrated
//   Multiply), Slope (`deg`, 256-entry palette LUT), Aspect (`0..360 deg`
//   cyclic compass wheel with neutral flat gray), and hypsometric Elevation
//   (`m`, 256-entry palette LUT).

const RELIEF_MODE_HILLSHADE: u32 = 0u;
const RELIEF_MODE_SLOPE: u32 = 1u;
const RELIEF_MODE_ASPECT: u32 = 2u;
const RELIEF_MODE_ELEVATION: u32 = 3u;

const RELIEF_BLEND_NORMAL: u32 = 0u;
const RELIEF_BLEND_MULTIPLY: u32 = 1u;

struct ReliefPatchUniform {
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
    /// Sun azimuth clockwise from geodetic North in radians.
    sun_azimuth_rad: f32,
    /// Sun altitude above the horizon in radians.
    sun_altitude_rad: f32,
    /// Hillshade vertical exaggeration factor.
    z_factor: f32,
    /// Reciprocal slope upper stretch bound (`1.0 / slope_max_deg`).
    slope_inv_max_deg: f32,
    /// `0u` = Hillshade, `1u` = Slope, `2u` = Aspect, `3u` = Elevation.
    relief_mode: u32,
    /// `0u` = Normal alpha blend, `1u` = linear-light Multiply blend.
    blend_mode: u32,
    /// Carrier tile pyramid level (`0` = native base pixels; derivatives scale by `2^-carrier_level`).
    carrier_level: u32,
    /// Non-zero to reverse the slope/elevation colormap LUT.
    invert_colormap: u32,
    /// Lower hypsometric elevation bound in metres.
    elev_min_m: f32,
    /// Reciprocal elevation stretch span (`1.0 / (elev_max_m - elev_min_m)`).
    elev_inv_range: f32,
};

@group(0) @binding(0) var<uniform> camera: CameraUniform;
@group(1) @binding(0) var<uniform> tile: ReliefPatchUniform;
@group(2) @binding(0) var tile_tex: texture_2d<f32>;
@group(3) @binding(0) var<uniform> palette: PaletteUniform;

struct ReliefVsOut {
    @builtin(position) clip: vec4<f32>,
    /// Eye-relative ECEF position (`P - E`, metres).
    @location(0) world: vec3<f32>,
    /// Outward WGS84 geodetic surface normal.
    @location(1) normal: vec3<f32>,
    /// Cell-local texture coordinates in `[0, 1]^2`.
    @location(2) uv: vec2<f32>,
    /// Contravariant ECEF tangent `T^x` (`base-px / m`).
    @location(3) tangent_x: vec3<f32>,
    /// Contravariant ECEF tangent `T^y` (`base-px / m`).
    @location(4) tangent_y: vec3<f32>,
};

@vertex
fn vs_relief(
    @location(0) rel_pos: vec3<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) uv: vec2<f32>,
    @location(3) tangent_x: vec3<f32>,
    @location(4) tangent_y: vec3<f32>,
) -> ReliefVsOut {
    var out: ReliefVsOut;
    let rel = tile.offset_eye + rel_pos;
    out.clip = camera.view_proj * vec4<f32>(rel, 1.0);
    out.world = rel;
    out.normal = normal;
    out.uv = uv;
    out.tangent_x = tangent_x;
    out.tangent_y = tangent_y;
    return out;
}

fn hsv_srgb_to_linear_rgb(h_deg: f32, s: f32, v: f32) -> vec3<f32> {
    let h = (h_deg % 360.0 + 360.0) % 360.0;
    let c = v * s;
    let x = c * (1.0 - abs(((h / 60.0) % 2.0) - 1.0));
    let m = v - c;
    var rgb = vec3<f32>(0.0);
    if h < 60.0 {
        rgb = vec3<f32>(c, x, 0.0);
    } else if h < 120.0 {
        rgb = vec3<f32>(x, c, 0.0);
    } else if h < 180.0 {
        rgb = vec3<f32>(0.0, c, x);
    } else if h < 240.0 {
        rgb = vec3<f32>(0.0, x, c);
    } else if h < 300.0 {
        rgb = vec3<f32>(x, 0.0, c);
    } else {
        rgb = vec3<f32>(c, 0.0, x);
    }
    let srgb = rgb + vec3<f32>(m);
    return vec3<f32>(
        srgb_to_linear_channel(srgb.r),
        srgb_to_linear_channel(srgb.g),
        srgb_to_linear_channel(srgb.b),
    );
}

fn load_texel_finite(tex: texture_2d<f32>, coord: vec2<i32>, max_coord: vec2<i32>) -> vec2<f32> {
    if coord.x < 0 || coord.y < 0 || coord.x > max_coord.x || coord.y > max_coord.y {
        return vec2<f32>(0.0, 0.0);
    }
    let v = textureLoad(tex, coord, 0).r;
    return select(vec2<f32>(0.0, 0.0), vec2<f32>(v, 1.0), is_finite_f32(v));
}

/// Evaluate raw finite-difference derivative along one axis using `±0.5`-texel
/// bilinear samples (exact central difference at pixel centers and bit-identical
/// across `gutter = 1` tile seams), with clean one-sided fallback at `NaN`,
/// `gutter = 0` tile borders, and outer raster boundaries.
fn axis_derivative_raw(
    tex: texture_2d<f32>,
    uv: vec2<f32>,
    delta_uv: vec2<f32>,
    center_sample: vec2<f32>,
    center_coord: vec2<i32>,
    axis_step: vec2<i32>,
    axis_coord_px: f32,
    axis_dim: f32,
    max_coord: vec2<i32>,
) -> f32 {
    // Reject bilinear taps that step past the outermost texel centers along the
    // active axis (`0.5..=axis_dim - 0.5`) so `sample_bilinear_r32f` clamping
    // never halves or flattens slopes along `gutter = 0` tile edges, while a
    // `1e-4`-texel slack keeps `gutter = 1` interior seams bit-identical.
    let lo_ok = 0.5 - 1e-4;
    let hi_ok = axis_dim - 0.5 + 1e-4;
    let neg_in_bounds = (axis_coord_px - 0.5) >= lo_ok && (axis_coord_px - 0.5) <= hi_ok;
    let pos_in_bounds = (axis_coord_px + 0.5) >= lo_ok && (axis_coord_px + 0.5) <= hi_ok;
    let center_in_bounds = axis_coord_px >= lo_ok && axis_coord_px <= hi_ok;

    let neg = sample_bilinear_r32f(tex, uv - delta_uv, 0);
    let pos = sample_bilinear_r32f(tex, uv + delta_uv, 0);
    let neg_pure = neg_in_bounds && neg.y >= 0.999 && is_finite_f32(neg.x);
    let pos_pure = pos_in_bounds && pos.y >= 0.999 && is_finite_f32(pos.x);
    let center_pure = center_in_bounds && center_sample.y >= 0.999 && is_finite_f32(center_sample.x);

    if neg_pure && pos_pure {
        return pos.x - neg.x;
    }
    if pos_pure && center_pure {
        return 2.0 * (pos.x - center_sample.x);
    }
    if neg_pure && center_pure {
        return 2.0 * (center_sample.x - neg.x);
    }

    // Integer texel one-sided fallback for outer half-pixel border slivers where
    // a NaN halo or `gutter = 0` edge sits immediately next to the first valid pixel.
    let tc = load_texel_finite(tex, center_coord, max_coord);
    let tl = load_texel_finite(tex, center_coord - axis_step, max_coord);
    let tr = load_texel_finite(tex, center_coord + axis_step, max_coord);
    if tl.y > 0.5 && tr.y > 0.5 {
        return 0.5 * (tr.x - tl.x);
    }
    if tr.y > 0.5 && tc.y > 0.5 {
        return tr.x - tc.x;
    }
    if tl.y > 0.5 && tc.y > 0.5 {
        return tc.x - tl.x;
    }
    return 0.0;
}

@fragment
fn fs_relief(in: ReliefVsOut) -> @location(0) vec4<f32> {
    let sample_uv = tile.uv_rect.xy + in.uv * tile.uv_rect.zw;

    if dot(in.normal, -in.world) <= 0.0 {
        discard;
    }

    let opacity = clamp(tile.opacity, 0.0, 1.0);
    if opacity <= 0.001 {
        discard;
    }

    let center = sample_bilinear_r32f(tile_tex, sample_uv, 0);
    if center.y < 0.5 {
        discard;
    }
    let physical_center = fma(center.x, tile.scale, tile.offset);
    if !is_finite_f32(physical_center) {
        discard;
    }

    if tile.relief_mode == RELIEF_MODE_ELEVATION {
        let lut_color = sample_palette_lut_inverted(
            (physical_center - tile.elev_min_m) * tile.elev_inv_range,
            tile.invert_colormap,
        );
        let alpha = lut_color.a * opacity;
        if alpha <= 0.001 {
            discard;
        }
        return vec4<f32>(lut_color.rgb, alpha);
    }

    let dims_i = vec2<i32>(textureDimensions(tile_tex, 0));
    let max_coord = max(dims_i - vec2<i32>(1, 1), vec2<i32>(0, 0));
    let dims = max(vec2<f32>(dims_i), vec2<f32>(1.0));
    let half_step = vec2<f32>(0.5) / dims;
    let clamped_uv = clamp(sample_uv, vec2<f32>(0.0), vec2<f32>(1.0));
    let coord_px = clamped_uv * dims;
    // Clamp `center_coord` to the valid interior texel span of `tile.uv_rect`
    // so exact right/bottom boundaries (`in.uv == 1.0`) never land on the
    // outer `NaN` gutter ring during integer one-sided fallback.
    let rect_lo = vec2<i32>(floor(clamp(tile.uv_rect.xy, vec2<f32>(0.0), vec2<f32>(1.0)) * dims + vec2<f32>(1e-4)));
    let rect_hi = vec2<i32>(ceil(clamp(tile.uv_rect.xy + tile.uv_rect.zw, vec2<f32>(0.0), vec2<f32>(1.0)) * dims - vec2<f32>(1e-4))) - vec2<i32>(1, 1);
    let valid_lo = clamp(rect_lo, vec2<i32>(0, 0), max_coord);
    let valid_hi = clamp(max(rect_hi, valid_lo), vec2<i32>(0, 0), max_coord);
    let center_coord = clamp(vec2<i32>(floor(coord_px)), valid_lo, valid_hi);

    let dz_du_raw = axis_derivative_raw(
        tile_tex,
        sample_uv,
        vec2<f32>(half_step.x, 0.0),
        center,
        center_coord,
        vec2<i32>(1, 0),
        coord_px.x,
        dims.x,
        max_coord,
    );
    let dz_dv_raw = axis_derivative_raw(
        tile_tex,
        sample_uv,
        vec2<f32>(0.0, half_step.y),
        center,
        center_coord,
        vec2<i32>(0, 1),
        coord_px.y,
        dims.y,
        max_coord,
    );

    let level_scale = tile.scale * exp2(-f32(tile.carrier_level));
    let dz_dx = dz_du_raw * level_scale;
    let dz_dy = dz_dv_raw * level_scale;

    let n = normalize(in.normal);
    let raw_grad = in.tangent_x * dz_dx + in.tangent_y * dz_dy;
    let grad = raw_grad - n * dot(raw_grad, n);
    let grad_mag = length(grad);
    if !is_finite_f32(grad_mag) {
        discard;
    }

    // Local geodetic ENU tangent basis derived directly from outward ECEF normal.
    let east_raw = vec3<f32>(-n.y, n.x, 0.0);
    let east_len_sq = dot(east_raw, east_raw);
    let has_enu = east_len_sq > 1e-12;
    let e_east = select(vec3<f32>(0.0, 1.0, 0.0), east_raw * inverseSqrt(max(east_len_sq, 1e-12)), has_enu);
    let e_north = normalize(cross(n, e_east));

    if tile.relief_mode == RELIEF_MODE_SLOPE {
        let slope_deg = degrees(atan(grad_mag));
        let lut_color = sample_palette_lut_inverted(
            slope_deg * tile.slope_inv_max_deg,
            tile.invert_colormap,
        );
        let alpha = lut_color.a * opacity;
        if alpha <= 0.001 {
            discard;
        }
        return vec4<f32>(lut_color.rgb, alpha);
    }

    if tile.relief_mode == RELIEF_MODE_ASPECT {
        if grad_mag < 1e-6 || !has_enu {
            let flat = srgb_to_linear_channel(0.55);
            return vec4<f32>(flat, flat, flat, opacity);
        }
        let down_east = dot(-grad, e_east);
        let down_north = dot(-grad, e_north);
        let aspect_deg = degrees(atan2(down_east, down_north));
        let rgb = hsv_srgb_to_linear_rgb(aspect_deg, 0.72, 0.88);
        return vec4<f32>(rgb, opacity);
    }

    // Default: RELIEF_MODE_HILLSHADE.
    let n_surf = normalize(n - grad * tile.z_factor);
    let cos_alt = cos(tile.sun_altitude_rad);
    let sin_alt = sin(tile.sun_altitude_rad);
    let sun_dir = cos_alt * (sin(tile.sun_azimuth_rad) * e_east + cos(tile.sun_azimuth_rad) * e_north)
        + sin_alt * n;
    let shade = clamp(dot(n_surf, sun_dir), 0.0, 1.0);

    if tile.blend_mode == RELIEF_BLEND_MULTIPLY {
        // Shadow-calibrated linear-light Multiply: flat terrain stays neutral (1.0),
        // shadows darken smoothly down to 0.15; hardware blend computes
        // `dst * mix(1.0, factor, opacity)` via `src = Dst, dst = OneMinusSrcAlpha`.
        let factor = clamp(0.15 + 0.85 * shade / max(sin_alt, 0.25), 0.15, 1.0);
        let premul = factor * opacity;
        return vec4<f32>(premul, premul, premul, opacity);
    }

    let gray = srgb_to_linear_channel(shade);
    return vec4<f32>(gray, gray, gray, opacity);
}
