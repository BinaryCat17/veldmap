// Shared bounded `BandExpr` stack-machine interpreter and boolean-`R8Uint` QA
// mask check included by `band_math_reduce.wgsl` and `band_math_composite.wgsl`.
//
// Opcodes match `veldmap_core::expr::op` 1:1.

const COMPOSITE_MODE_SCALAR_EXPR: u32 = 0u;
const COMPOSITE_MODE_RGB_COMPOSITE: u32 = 1u;
const COMPOSITE_MODE_RGB_SRGB_INPUT: u32 = 2u;

const DIFF_SIGN_POST_MINUS_PRE: u32 = 0u;
const DIFF_SIGN_PRE_MINUS_POST: u32 = 1u;

const OP_PUSH_BAND: u32 = 1u;
const OP_PUSH_CONST: u32 = 2u;
const OP_NEG: u32 = 3u;
const OP_ABS: u32 = 4u;
const OP_SQRT: u32 = 5u;
const OP_LN: u32 = 6u;
const OP_LOG10: u32 = 7u;
const OP_ADD: u32 = 8u;
const OP_SUB: u32 = 9u;
const OP_MUL: u32 = 10u;
const OP_DIV: u32 = 11u;
const OP_MIN: u32 = 12u;
const OP_MAX: u32 = 13u;
const OP_CLAMP: u32 = 14u;
const OP_POW: u32 = 15u;
const OP_NDIFF: u32 = 16u;

const EXPR_DIV_EPS: f32 = 1e-6;
const INV_LOG2_10: f32 = 0.3010299956639812;

struct ScalarEval {
    value: f32,
    valid: bool,
};

fn load_band_f32(tex: texture_2d<f32>, px: vec2<i32>) -> ScalarEval {
    let dims = vec2<i32>(textureDimensions(tex, 0));
    if px.x < 0 || px.y < 0 || px.x >= dims.x || px.y >= dims.y {
        return ScalarEval(0.0, false);
    }
    let v = textureLoad(tex, px, 0).r;
    if !is_finite_f32(v) {
        return ScalarEval(0.0, false);
    }
    return ScalarEval(v, true);
}

fn read_vm_op(ops: array<vec4<u32>, 8>, idx: u32) -> u32 {
    let v = ops[idx >> 2u];
    let lane = idx & 3u;
    if lane == 0u {
        return v.x;
    }
    if lane == 1u {
        return v.y;
    }
    if lane == 2u {
        return v.z;
    }
    return v.w;
}

fn read_vm_const(consts: array<vec4<f32>, 4>, idx: u32) -> f32 {
    let v = consts[idx >> 2u];
    let lane = idx & 3u;
    if lane == 0u {
        return v.x;
    }
    if lane == 1u {
        return v.y;
    }
    if lane == 2u {
        return v.z;
    }
    return v.w;
}

fn select_band_value(vals: vec4<f32>, idx: u32) -> f32 {
    if idx == 0u {
        return vals.x;
    }
    if idx == 1u {
        return vals.y;
    }
    if idx == 2u {
        return vals.z;
    }
    return vals.w;
}

fn select_band_valid(valid: vec4<u32>, idx: u32) -> bool {
    if idx == 0u {
        return valid.x != 0u;
    }
    if idx == 1u {
        return valid.y != 0u;
    }
    if idx == 2u {
        return valid.z != 0u;
    }
    if idx == 3u {
        return valid.w != 0u;
    }
    return false;
}

/// Execute a bounded stack-machine `BandExpr` (`<= 32` ops, `<= 16` consts,
/// `<= 8` stack slots) against up to 4 pre-loaded band samples.
fn eval_band_expr(
    band_vals: vec4<f32>,
    band_valid: vec4<u32>,
    ops: array<vec4<u32>, 8>,
    consts: array<vec4<f32>, 4>,
    op_len: u32,
) -> ScalarEval {
    let count = min(op_len, 32u);
    if count == 0u {
        return ScalarEval(0.0, false);
    }

    var stack: array<f32, 8>;
    var sp: u32 = 0u;

    for (var pc: u32 = 0u; pc < count; pc = pc + 1u) {
        let inst = read_vm_op(ops, pc);
        let opcode = inst & 0xFFu;
        let arg = inst >> 8u;

        if opcode == OP_PUSH_BAND {
            if !select_band_valid(band_valid, arg) || sp >= 8u {
                return ScalarEval(0.0, false);
            }
            stack[sp] = select_band_value(band_vals, arg);
            sp = sp + 1u;
        } else if opcode == OP_PUSH_CONST {
            if arg >= 16u || sp >= 8u {
                return ScalarEval(0.0, false);
            }
            stack[sp] = read_vm_const(consts, arg);
            sp = sp + 1u;
        } else if opcode == OP_NEG {
            if sp < 1u {
                return ScalarEval(0.0, false);
            }
            stack[sp - 1u] = -stack[sp - 1u];
        } else if opcode == OP_ABS {
            if sp < 1u {
                return ScalarEval(0.0, false);
            }
            stack[sp - 1u] = abs(stack[sp - 1u]);
        } else if opcode == OP_SQRT {
            if sp < 1u {
                return ScalarEval(0.0, false);
            }
            let x = stack[sp - 1u];
            if !is_finite_f32(x) || x < 0.0 {
                return ScalarEval(0.0, false);
            }
            stack[sp - 1u] = sqrt(x);
        } else if opcode == OP_LN {
            if sp < 1u {
                return ScalarEval(0.0, false);
            }
            let x = stack[sp - 1u];
            if !is_finite_f32(x) || x <= 0.0 {
                return ScalarEval(0.0, false);
            }
            let r = log(x);
            if !is_finite_f32(r) {
                return ScalarEval(0.0, false);
            }
            stack[sp - 1u] = r;
        } else if opcode == OP_LOG10 {
            if sp < 1u {
                return ScalarEval(0.0, false);
            }
            let x = stack[sp - 1u];
            if !is_finite_f32(x) || x <= 0.0 {
                return ScalarEval(0.0, false);
            }
            let r = log2(x) * INV_LOG2_10;
            if !is_finite_f32(r) {
                return ScalarEval(0.0, false);
            }
            stack[sp - 1u] = r;
        } else if opcode == OP_CLAMP {
            if sp < 3u {
                return ScalarEval(0.0, false);
            }
            let hi = stack[sp - 1u];
            let lo = stack[sp - 2u];
            let x = stack[sp - 3u];
            sp = sp - 2u;
            if !is_finite_f32(x) || !is_finite_f32(lo) || !is_finite_f32(hi) || lo > hi {
                return ScalarEval(0.0, false);
            }
            stack[sp - 1u] = clamp(x, lo, hi);
        } else {
            if sp < 2u {
                return ScalarEval(0.0, false);
            }
            let b = stack[sp - 1u];
            let a = stack[sp - 2u];
            sp = sp - 1u;
            if !is_finite_f32(a) || !is_finite_f32(b) {
                return ScalarEval(0.0, false);
            }
            var r: f32 = 0.0;
            if opcode == OP_ADD {
                r = a + b;
            } else if opcode == OP_SUB {
                r = a - b;
            } else if opcode == OP_MUL {
                r = a * b;
            } else if opcode == OP_DIV {
                if abs(b) < EXPR_DIV_EPS {
                    return ScalarEval(0.0, false);
                }
                r = a / b;
            } else if opcode == OP_MIN {
                r = min(a, b);
            } else if opcode == OP_MAX {
                r = max(a, b);
            } else if opcode == OP_POW {
                if a < 0.0 || (a == 0.0 && b <= 0.0) {
                    return ScalarEval(0.0, false);
                }
                if a == 0.0 {
                    r = 0.0;
                } else {
                    r = pow(a, b);
                }
            } else if opcode == OP_NDIFF {
                let a_pos = max(a, 0.0);
                let b_pos = max(b, 0.0);
                let denom = a_pos + b_pos;
                if denom < EXPR_DIV_EPS {
                    return ScalarEval(0.0, false);
                }
                r = (a_pos - b_pos) / denom;
            } else {
                return ScalarEval(0.0, false);
            }
            if !is_finite_f32(r) {
                return ScalarEval(0.0, false);
            }
            stack[sp - 1u] = r;
        }
    }

    if sp != 1u || !is_finite_f32(stack[0]) {
        return ScalarEval(0.0, false);
    }
    return ScalarEval(stack[0], true);
}

/// Return `true` when boolean QA masking is enabled and the `R8Uint` mask
/// scratch texel at `px` is non-zero (`1u` = masked, `0u` = clear/uncovered).
fn is_qa_masked(
    mask: texture_2d<u32>,
    px: vec2<i32>,
    enabled: u32,
) -> bool {
    if enabled == 0u {
        return false;
    }
    let mdims = vec2<i32>(textureDimensions(mask, 0));
    if px.x >= 0 && px.y >= 0 && px.x < mdims.x && px.y < mdims.y {
        return textureLoad(mask, px, 0).r != 0u;
    }
    return false;
}
