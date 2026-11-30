// Fullscreen Epoch A scalar reduction pass for dual-epoch temporal diffing.
//
// Reads ONLY `scratch[0..N]` (up to 3 `R32Float` bands) plus optional boolean
// `R8Uint` QA mask from a non-overlapping read-only bind group `@group(0)` and
// writes the reduced `BandExpr` scalar value into `scratch[N]` (`R32Float`,
// `blend: None`, `LoadOp::Load` over a quiet-NaN-cleared target), executing
// `discard;` when masked, uncovered, or singular so earlier scenes' valid
// pixels are preserved with zero read/write texture hazards.

struct BandMathReduceUniform {
    ops: array<vec4<u32>, 8>,
    consts: array<vec4<f32>, 4>,
    op_len: u32,
    mask_enabled: u32,
    _pad0: u32,
    _pad1: u32,
};

@group(0) @binding(0) var band0_tex: texture_2d<f32>;
@group(0) @binding(1) var band1_tex: texture_2d<f32>;
@group(0) @binding(2) var band2_tex: texture_2d<f32>;
@group(0) @binding(3) var mask_tex: texture_2d<u32>;

@group(1) @binding(0) var<uniform> params: BandMathReduceUniform;

@fragment
fn fs_reduce(@builtin(position) frag_pos: vec4<f32>) -> @location(0) f32 {
    let px = vec2<i32>(i32(frag_pos.x), i32(frag_pos.y));

    if is_qa_masked(mask_tex, px, params.mask_enabled) {
        discard;
    }

    let b0 = load_band_f32(band0_tex, px);
    let b1 = load_band_f32(band1_tex, px);
    let b2 = load_band_f32(band2_tex, px);
    let vals = vec4<f32>(b0.value, b1.value, b2.value, 0.0);
    let valid = vec4<u32>(
        select(0u, 1u, b0.valid),
        select(0u, 1u, b1.valid),
        select(0u, 1u, b2.valid),
        0u,
    );

    let res = eval_band_expr(vals, valid, params.ops, params.consts, params.op_len);
    if !res.valid {
        discard;
    }
    return res.value;
}
