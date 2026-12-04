// Fullscreen screen-space physical Band Math (`BandExpr` stack-machine scalar
// evaluation, 3-band RGB compositing with C1 highlight shoulder, and dual-epoch
// scalar diffing with `DiffSign`) onto the `Rgba8UnormSrgb` globe buffer or
// `rgba_scratch[slot]` bake target (3 bind groups total; RGBA scratch
// presentation lives in `scratch_present.wgsl`).

const RGB_SHOULDER_KNEE: f32 = 0.80;

struct BandMathCompositeUniform {
    ops: array<vec4<u32>, 8>,
    consts: array<vec4<f32>, 4>,
    /// `.xyz` = per-channel RGB min, `.w` = `inv_gamma`.
    rgb_min: vec4<f32>,
    /// `.xyz` = per-channel RGB inv range, `.w` = layer `opacity`.
    rgb_inv_range: vec4<f32>,
    stretch_min: f32,
    stretch_inv_range: f32,
    /// `0` = `ScalarExpr`, `1` = `RgbComposite` (linear reflectance -> hardware sRGB),
    /// `2` = `RgbCompositeSrgbInput` (8-bit display sRGB -> linear -> hardware sRGB),
    /// `3` = `ScalarExprBake` (multi-scene scalar bake into `rgba_scratch[0]`).
    mode: u32,
    op_len: u32,
    invert_colormap: u32,
    mask_enabled: u32,
    /// When `1..=3`, diff against reduced Epoch A scalar stored in `band{diff_slot}_tex`.
    diff_slot: u32,
    /// `0` = `PostMinusPre` (`B - A`), `1` = `PreMinusPost` (`A - B`, e.g. `dNBR`).
    diff_sign: u32,
    /// When non-zero (multi-scene Epoch A `TemporalDiff` with active QA),
    /// non-finite `band{diff_slot}_tex` samples read `epoch_a_qa_matte_tex > 0.5`
    /// instead of the single-scene `-INFINITY` sentinel.
    epoch_a_matte_enabled: u32,
    /// When non-zero (physical linear reflectance RGB on default/low stretch),
    /// applies `soft_knee_highlight_shoulder` above `u = 0.80`; `0u` clamps
    /// linearly to `[0, 1]` so manual full-range stretches reach pure `1.0`.
    rgb_shoulder_enabled: u32,
    _pad0: u32,
    _pad1: u32,
};

@group(0) @binding(0) var band0_tex: texture_2d<f32>;
@group(0) @binding(1) var band1_tex: texture_2d<f32>;
@group(0) @binding(2) var band2_tex: texture_2d<f32>;
@group(0) @binding(3) var band3_tex: texture_2d<f32>;
@group(0) @binding(4) var mask_tex: texture_2d<u32>;
@group(0) @binding(5) var epoch_a_qa_matte_tex: texture_2d<f32>;

@group(1) @binding(0) var<uniform> params: BandMathCompositeUniform;
@group(2) @binding(0) var<uniform> palette: PaletteUniform;

/// C1-continuous, strictly monotonic, globally concave highlight roll-off
/// shoulder for physical linear RGB reflectance (`input_is_srgb == false` and
/// `params.rgb_shoulder_enabled != 0u`):
/// - Exact identity `out = u` for `u <= 0.80` (`rho <= 0.24` on default
///   `0.0..0.30` range, keeping vegetation/soil/urban colors untouched).
/// - Smoothly compresses super-white highlights (`u > 0.80`, e.g. snow and
///   glaciers `rho = 0.30..1.00+`) asymptotically below `1.0` so snow ridges
///   and drifts preserve crisp tonal detail instead of clipping to flat white.
fn soft_knee_highlight_shoulder(u: f32) -> f32 {
    if !is_finite_f32(u) {
        return select(0.0, 1.0, u > 0.0);
    }
    let clamped = max(u, 0.0);
    if clamped <= RGB_SHOULDER_KNEE {
        return clamped;
    }
    let over = min(clamped - RGB_SHOULDER_KNEE, 1000.0);
    let span = 1.0 - RGB_SHOULDER_KNEE;
    let over2 = over * over;
    let num = over + 3.5 * over2;
    let den = span + 4.5 * over + 3.5 * over2;
    return min(RGB_SHOULDER_KNEE + span * (num / den), 1.0);
}

fn stretch_band_rgb_linear(px: vec2<i32>, input_is_srgb: bool) -> vec4<f32> {
    if is_qa_masked(mask_tex, px, params.mask_enabled) {
        return vec4<f32>(0.0, 0.0, 0.0, 0.0);
    }
    let r = load_band_f32(band0_tex, px);
    let g = load_band_f32(band1_tex, px);
    let b = load_band_f32(band2_tex, px);
    if !r.valid || !g.valid || !b.valid {
        return vec4<f32>(0.0, 0.0, 0.0, 0.0);
    }
    let ur = (r.value - params.rgb_min.x) * params.rgb_inv_range.x;
    let ug = (g.value - params.rgb_min.y) * params.rgb_inv_range.y;
    let ub = (b.value - params.rgb_min.z) * params.rgb_inv_range.z;
    var sr: f32;
    var sg: f32;
    var sb: f32;
    if input_is_srgb || params.rgb_shoulder_enabled == 0u {
        sr = clamp(ur, 0.0, 1.0);
        sg = clamp(ug, 0.0, 1.0);
        sb = clamp(ub, 0.0, 1.0);
    } else {
        sr = soft_knee_highlight_shoulder(ur);
        sg = soft_knee_highlight_shoulder(ug);
        sb = soft_knee_highlight_shoulder(ub);
    }
    let inv_gamma = params.rgb_min.w;
    if abs(inv_gamma - 1.0) > 1e-4 {
        sr = select(0.0, pow(max(sr, 1e-12), inv_gamma), sr > 0.0);
        sg = select(0.0, pow(max(sg, 1e-12), inv_gamma), sg > 0.0);
        sb = select(0.0, pow(max(sb, 1e-12), inv_gamma), sb > 0.0);
    }
    if input_is_srgb {
        return vec4<f32>(
            srgb_to_linear_channel(sr),
            srgb_to_linear_channel(sg),
            srgb_to_linear_channel(sb),
            1.0,
        );
    }
    return vec4<f32>(sr, sg, sb, 1.0);
}

struct DiffEpochASample {
    value: f32,
    valid: bool,
    qa_masked: bool,
};

fn load_epoch_a_qa_matte(px: vec2<i32>) -> bool {
    let dims = vec2<i32>(textureDimensions(epoch_a_qa_matte_tex, 0));
    if px.x < 0 || px.y < 0 || px.x >= dims.x || px.y >= dims.y {
        return false;
    }
    return textureLoad(epoch_a_qa_matte_tex, px, 0).r > 0.5;
}

fn load_diff_epoch_a_sample(px: vec2<i32>, slot: u32) -> DiffEpochASample {
    var raw: f32;
    if slot == 1u {
        let dims = vec2<i32>(textureDimensions(band1_tex, 0));
        if px.x < 0 || px.y < 0 || px.x >= dims.x || px.y >= dims.y {
            return DiffEpochASample(0.0, false, false);
        }
        raw = textureLoad(band1_tex, px, 0).r;
    } else if slot == 2u {
        let dims = vec2<i32>(textureDimensions(band2_tex, 0));
        if px.x < 0 || px.y < 0 || px.x >= dims.x || px.y >= dims.y {
            return DiffEpochASample(0.0, false, false);
        }
        raw = textureLoad(band2_tex, px, 0).r;
    } else {
        let dims = vec2<i32>(textureDimensions(band3_tex, 0));
        if px.x < 0 || px.y < 0 || px.x >= dims.x || px.y >= dims.y {
            return DiffEpochASample(0.0, false, false);
        }
        raw = textureLoad(band3_tex, px, 0).r;
    }
    if is_finite_f32(raw) {
        return DiffEpochASample(raw, true, false);
    }
    var qa_masked = false;
    if params.epoch_a_matte_enabled != 0u {
        qa_masked = load_epoch_a_qa_matte(px);
    } else {
        qa_masked = is_reduce_qa_masked(raw);
    }
    return DiffEpochASample(0.0, false, qa_masked);
}

fn has_optical_bands_for_scalar(
    b0: ScalarEval,
    b1: ScalarEval,
    b2: ScalarEval,
    b3: ScalarEval,
    diff_slot: u32,
) -> bool {
    if diff_slot == 0u {
        return b0.valid || b1.valid || b2.valid || b3.valid;
    }
    if diff_slot == 1u {
        return b0.valid;
    }
    if diff_slot == 2u {
        return b0.valid || b1.valid;
    }
    return b0.valid || b1.valid || b2.valid;
}

/// Alpha-only (`ColorWrites::ALPHA`, `BlendOperation::Max`) companion pass for
/// multi-scene scalar `CloudFreeComposite` and `TemporalDiff` Epoch B bakes:
/// writes `QA_MATTE_SENTINEL_ALPHA` (`128/255`) on in-footprint QA-masked
/// pixels without modifying `.rgb` or overwriting clear (`255/255`) scenes.
@fragment
fn fs_composite_qa_matte(@builtin(position) frag_pos: vec4<f32>) -> @location(0) vec4<f32> {
    let px = vec2<i32>(i32(frag_pos.x), i32(frag_pos.y));
    if params.mode != COMPOSITE_MODE_SCALAR_EXPR_BAKE {
        discard;
    }
    let mask_state = load_qa_mask_state(mask_tex, px, params.mask_enabled);
    if mask_state == QA_MASK_NODATA {
        discard;
    }
    let b0 = load_band_f32(band0_tex, px);
    let b1 = load_band_f32(band1_tex, px);
    let b2 = load_band_f32(band2_tex, px);
    let b3 = load_band_f32(band3_tex, px);
    if !has_optical_bands_for_scalar(b0, b1, b2, b3, params.diff_slot) {
        discard;
    }
    if params.diff_slot != 0u {
        let epoch_a = load_diff_epoch_a_sample(px, params.diff_slot);
        if !epoch_a.valid && !epoch_a.qa_masked {
            discard;
        }
        if mask_state == QA_MASK_IN_FOOTPRINT {
            return vec4<f32>(0.0, 0.0, 0.0, QA_MATTE_SENTINEL_ALPHA);
        }
        if epoch_a.qa_masked {
            let vals = vec4<f32>(b0.value, b1.value, b2.value, b3.value);
            let valid = vec4<u32>(
                select(0u, 1u, b0.valid),
                select(0u, 1u, b1.valid),
                select(0u, 1u, b2.valid),
                select(0u, 1u, b3.valid),
            );
            let res = eval_band_expr(vals, valid, params.ops, params.consts, params.op_len);
            if !res.valid {
                discard;
            }
            return vec4<f32>(0.0, 0.0, 0.0, QA_MATTE_SENTINEL_ALPHA);
        }
        discard;
    }
    if mask_state == QA_MASK_IN_FOOTPRINT {
        return vec4<f32>(0.0, 0.0, 0.0, QA_MATTE_SENTINEL_ALPHA);
    }
    discard;
}

@fragment
fn fs_composite(@builtin(position) frag_pos: vec4<f32>) -> @location(0) vec4<f32> {
    let px = vec2<i32>(i32(frag_pos.x), i32(frag_pos.y));
    let opacity = clamp(params.rgb_inv_range.w, 0.0, 1.0);
    if opacity <= 0.001 {
        discard;
    }

    var out_color: vec4<f32>;

    if params.mode == COMPOSITE_MODE_RGB_COMPOSITE
        || params.mode == COMPOSITE_MODE_RGB_SRGB_INPUT
    {
        let input_is_srgb = params.mode == COMPOSITE_MODE_RGB_SRGB_INPUT;
        out_color = stretch_band_rgb_linear(px, input_is_srgb);
    } else {
        let is_bake = params.mode == COMPOSITE_MODE_SCALAR_EXPR_BAKE;
        let mask_state = load_qa_mask_state(mask_tex, px, params.mask_enabled);
        if mask_state == QA_MASK_NODATA {
            discard;
        }

        let b0 = load_band_f32(band0_tex, px);
        let b1 = load_band_f32(band1_tex, px);
        let b2 = load_band_f32(band2_tex, px);
        let b3 = load_band_f32(band3_tex, px);

        if mask_state == QA_MASK_IN_FOOTPRINT {
            if is_bake || !has_optical_bands_for_scalar(b0, b1, b2, b3, params.diff_slot) {
                discard;
            }
            if params.diff_slot != 0u {
                let epoch_a = load_diff_epoch_a_sample(px, params.diff_slot);
                if !epoch_a.valid && !epoch_a.qa_masked {
                    discard;
                }
            }
            out_color = vec4<f32>(QA_MATTE_LINEAR_RGB, QA_MATTE_ALPHA);
        } else {
            let vals = vec4<f32>(b0.value, b1.value, b2.value, b3.value);
            let valid = vec4<u32>(
                select(0u, 1u, b0.valid),
                select(0u, 1u, b1.valid),
                select(0u, 1u, b2.valid),
                select(0u, 1u, b3.valid),
            );

            let res = eval_band_expr(vals, valid, params.ops, params.consts, params.op_len);
            if !res.valid {
                discard;
            }
            var val = res.value;

            // Optional dual-epoch scalar diff honoring `DiffSign`.
            if params.diff_slot != 0u {
                let epoch_a = load_diff_epoch_a_sample(px, params.diff_slot);
                if epoch_a.qa_masked {
                    if is_bake {
                        discard;
                    }
                    let matte_alpha = QA_MATTE_ALPHA * opacity;
                    if matte_alpha <= 0.001 {
                        discard;
                    }
                    return vec4<f32>(QA_MATTE_LINEAR_RGB, matte_alpha);
                }
                if !epoch_a.valid {
                    discard;
                }
                if params.diff_sign == DIFF_SIGN_PRE_MINUS_POST {
                    val = epoch_a.value - val;
                } else {
                    val = val - epoch_a.value;
                }
            }

            if !is_finite_f32(val) {
                discard;
            }

            out_color = sample_palette_lut_inverted(
                (val - params.stretch_min) * params.stretch_inv_range,
                params.invert_colormap,
            );
        }
    }

    let alpha = out_color.a * opacity;
    if alpha <= 0.001 {
        discard;
    }
    return vec4<f32>(out_color.rgb, alpha);
}
