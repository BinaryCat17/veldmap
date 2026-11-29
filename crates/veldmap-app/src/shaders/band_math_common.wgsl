// Shared scalar Band Math and `SCL` mask helpers included by
// `band_math_reduce.wgsl` and `band_math_composite.wgsl` so single-epoch,
// dual-epoch reduction, and final compositing evaluate identical formulas.

const COMPOSITE_MODE_NORMALIZED_DIFF: u32 = 0u;
const COMPOSITE_MODE_DIFFERENCE: u32 = 1u;
const COMPOSITE_MODE_RATIO: u32 = 2u;
const COMPOSITE_MODE_RGB_COMPOSITE: u32 = 3u;
const COMPOSITE_MODE_SINGLE_BAND_PASSTHROUGH: u32 = 4u;
const COMPOSITE_MODE_BAND_MATH_RGB_CROSS_FADE: u32 = 5u;
const COMPOSITE_MODE_DIRECT_DISPLAY_CROSS_FADE: u32 = 6u;
const COMPOSITE_MODE_RGBA0_PASSTHROUGH: u32 = 7u;
const COMPOSITE_MODE_RGBA0_MULTIPLY: u32 = 8u;

struct ScalarEval {
    value: f32,
    valid: bool,
};

/// Evaluate a 2-band scalar formula (`NormalizedDiff`, `Difference`, `Ratio`).
/// Unsupported modes return `valid = false` (caller discards or writes qNaN).
fn eval_scalar_formula(mode: u32, a: f32, b: f32) -> ScalarEval {
    if mode == COMPOSITE_MODE_NORMALIZED_DIFF {
        let denom = a + b;
        if abs(denom) < 1e-6 {
            return ScalarEval(0.0, false);
        }
        let v = (a - b) / denom;
        return ScalarEval(v, is_finite_f32(v));
    } else if mode == COMPOSITE_MODE_DIFFERENCE {
        let v = a - b;
        return ScalarEval(v, is_finite_f32(v));
    } else if mode == COMPOSITE_MODE_RATIO {
        if abs(b) < 1e-6 {
            return ScalarEval(0.0, false);
        }
        let v = a / b;
        return ScalarEval(v, is_finite_f32(v));
    }
    return ScalarEval(0.0, false);
}

/// Load and evaluate a scalar formula (`NormalizedDiff`, `Difference`, `Ratio`,
/// or `SingleBandPassthrough`) from `band0`/`band1` at pixel `px`.
///
/// `COMPOSITE_MODE_SINGLE_BAND_PASSTHROUGH` returns before loading `band1` so a
/// 1×1 dummy texture is never read out of bounds on single-band passthrough layers.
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
    if mode == COMPOSITE_MODE_SINGLE_BAND_PASSTHROUGH {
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
