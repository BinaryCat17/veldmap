// Fullscreen screen-space physical Band Math (`BandExpr` stack-machine scalar
// evaluation, 3-band RGB compositing, and dual-epoch scalar diffing with
// `DiffSign`) onto the `Rgba8UnormSrgb` globe buffer or `rgba_scratch[slot]`
// bake target (3 bind groups total; RGBA scratch presentation lives in
// `scratch_present.wgsl`).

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
    /// `2` = `RgbCompositeSrgbInput` (8-bit display sRGB -> linear -> hardware sRGB).
    mode: u32,
    op_len: u32,
    invert_colormap: u32,
    mask_enabled: u32,
    /// When `1..=3`, diff against reduced Epoch A scalar stored in `band{diff_slot}_tex`.
    diff_slot: u32,
    /// `0` = `PostMinusPre` (`B - A`), `1` = `PreMinusPost` (`A - B`, e.g. `dNBR`).
    diff_sign: u32,
};

@group(0) @binding(0) var band0_tex: texture_2d<f32>;
@group(0) @binding(1) var band1_tex: texture_2d<f32>;
@group(0) @binding(2) var band2_tex: texture_2d<f32>;
@group(0) @binding(3) var band3_tex: texture_2d<f32>;
@group(0) @binding(4) var mask_tex: texture_2d<u32>;

@group(1) @binding(0) var<uniform> params: BandMathCompositeUniform;
@group(2) @binding(0) var<uniform> palette: PaletteUniform;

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
    var sr = clamp((r.value - params.rgb_min.x) * params.rgb_inv_range.x, 0.0, 1.0);
    var sg = clamp((g.value - params.rgb_min.y) * params.rgb_inv_range.y, 0.0, 1.0);
    var sb = clamp((b.value - params.rgb_min.z) * params.rgb_inv_range.z, 0.0, 1.0);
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

fn load_diff_epoch_a(px: vec2<i32>, slot: u32) -> ScalarEval {
    if slot == 1u {
        return load_band_f32(band1_tex, px);
    } else if slot == 2u {
        return load_band_f32(band2_tex, px);
    }
    return load_band_f32(band3_tex, px);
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
        if is_qa_masked(mask_tex, px, params.mask_enabled) {
            discard;
        }

        let b0 = load_band_f32(band0_tex, px);
        let b1 = load_band_f32(band1_tex, px);
        let b2 = load_band_f32(band2_tex, px);
        let b3 = load_band_f32(band3_tex, px);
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
            let epoch_a = load_diff_epoch_a(px, params.diff_slot);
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

    let alpha = out_color.a * opacity;
    if alpha <= 0.001 {
        discard;
    }
    return vec4<f32>(out_color.rgb, alpha);
}
