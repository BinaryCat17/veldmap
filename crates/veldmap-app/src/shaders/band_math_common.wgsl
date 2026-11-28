// Shared scalar Band Math and `SCL` mask helpers included by
// `band_math_reduce.wgsl` and `band_math_composite.wgsl` so single-epoch,
// dual-epoch reduction, and final compositing evaluate identical formulas.

struct ScalarEval {
    value: f32,
    valid: bool,
};

/// Evaluate a 2-band scalar formula (`0 = (A-B)/(A+B)`, `1 = A-B`, `2 = A/B`).
/// Unsupported modes return `valid = false` (caller discards or writes qNaN).
fn eval_scalar_formula(mode: u32, a: f32, b: f32) -> ScalarEval {
    if mode == 0u {
        let denom = a + b;
        if abs(denom) < 1e-6 {
            return ScalarEval(0.0, false);
        }
        let v = (a - b) / denom;
        return ScalarEval(v, is_finite_f32(v));
    } else if mode == 1u {
        let v = a - b;
        return ScalarEval(v, is_finite_f32(v));
    } else if mode == 2u {
        if abs(b) < 1e-6 {
            return ScalarEval(0.0, false);
        }
        let v = a / b;
        return ScalarEval(v, is_finite_f32(v));
    }
    return ScalarEval(0.0, false);
}

/// Load and evaluate a scalar formula (`0 = (A-B)/(A+B)`, `1 = A-B`, `2 = A/B`,
/// `4 = single-band passthrough A`) from `band0`/`band1` at pixel `px`.
///
/// Mode `4u` returns before loading `band1` so a 1×1 dummy texture is never
/// read out of bounds on single-band passthrough layers.
fn eval_band_scalar(
    mode: u32,
    band0: texture_2d<f32>,
    band1: texture_2d<f32>,
    px: vec2<i32>,
) -> ScalarEval {
    let a = textureLoad(band0, px, 0).r;
    if !is_finite_f32(a) {
        return ScalarEval(0.0, false);
    }
    if mode == 4u {
        return ScalarEval(a, true);
    }
    let b = textureLoad(band1, px, 0).r;
    if !is_finite_f32(b) {
        return ScalarEval(0.0, false);
    }
    return eval_scalar_formula(mode, a, b);
}

/// Return `true` when `SCL` masking is enabled and the `R8Uint` mask texel at
/// `px` matches an enabled bit in `mask_bits` (`class < 32`).
fn is_scl_masked(
    mask: texture_2d<u32>,
    px: vec2<i32>,
    enabled: u32,
    mask_bits: u32,
) -> bool {
    if enabled == 0u {
        return false;
    }
    let mdims = vec2<i32>(textureDimensions(mask, 0));
    if px.x >= 0 && px.y >= 0 && px.x < mdims.x && px.y < mdims.y {
        let scl_class = textureLoad(mask, px, 0).r;
        if scl_class < 32u && ((mask_bits & (1u << scl_class)) != 0u) {
            return true;
        }
    }
    return false;
}
