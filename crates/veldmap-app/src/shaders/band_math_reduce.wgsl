// Fullscreen Epoch A scalar reduction pass (plus optional multi-scene `R8Unorm`
// QA matte accumulation pass) for dual-epoch temporal diffing.
//
// Reads ONLY `scratch[0..N]` (up to 3 `R32Float` bands) plus optional tri-state
// `R8Uint` QA mask (`0u` clear, `1u` swath nodata, `2u` in-footprint masked)
// from a non-overlapping read-only bind group `@group(0)` and writes the
// reduced `BandExpr` scalar value into `scratch[N]` (`R32Float`, `blend: None`,
// `LoadOp::Load` over a quiet-NaN-cleared target), executing `discard;` when
// masked, uncovered, or singular so earlier scenes' valid pixels are preserved
// with zero read/write texture hazards.
//
// - Single-scene Epoch A (`epoch_a.len() == 1`): uses the zero-VRAM `-INFINITY`
//   sentinel via `params.qa_masked_bits = 0xFF80_0000u`.
// - Multi-scene Epoch A (`epoch_a.len() > 1`) with active QA: `fs_reduce` sets
//   `params.qa_masked_bits = 0u` (writing finite valid scalars only), while
//   companion `fs_reduce_qa_matte` accumulates `1.0` via `BlendOperation::Max`
//   into a `1 B/px` `R8Unorm` target on in-footprint QA-masked pixels.

struct BandMathReduceUniform {
    ops: array<vec4<u32>, 8>,
    consts: array<vec4<f32>, 4>,
    op_len: u32,
    mask_enabled: u32,
    /// When non-zero (`0xFF80_0000u` = `-INFINITY` on single-scene Epoch A),
    /// writes this bit pattern for in-footprint QA-masked pixels; always `0u`
    /// on multi-scene Epoch A where `fs_reduce_qa_matte` tracks QA masking
    /// separately so valid fallback scenes are never overwritten.
    qa_masked_bits: u32,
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

    let mask_state = load_qa_mask_state(mask_tex, px, params.mask_enabled);
    if mask_state == QA_MASK_NODATA {
        discard;
    }

    let b0 = load_band_f32(band0_tex, px);
    let b1 = load_band_f32(band1_tex, px);
    let b2 = load_band_f32(band2_tex, px);

    if mask_state == QA_MASK_IN_FOOTPRINT {
        if params.qa_masked_bits != 0u && (b0.valid || b1.valid || b2.valid) {
            return bitcast<f32>(params.qa_masked_bits);
        }
        discard;
    }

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

/// Companion `BlendOperation::Max` pass targeting `epoch_a_qa_matte` (`R8Unorm`)
/// on multi-scene Epoch A `TemporalDiff` layers: writes `1.0` when the active
/// Epoch A scene has valid optical bands masked by an in-footprint QA class or
/// dilated cloud buffer (`QA_MASK_IN_FOOTPRINT`).
@fragment
fn fs_reduce_qa_matte(@builtin(position) frag_pos: vec4<f32>) -> @location(0) f32 {
    let px = vec2<i32>(i32(frag_pos.x), i32(frag_pos.y));
    let mask_state = load_qa_mask_state(mask_tex, px, params.mask_enabled);
    if mask_state != QA_MASK_IN_FOOTPRINT {
        discard;
    }
    let b0 = load_band_f32(band0_tex, px);
    let b1 = load_band_f32(band1_tex, px);
    let b2 = load_band_f32(band2_tex, px);
    if !(b0.valid || b1.valid || b2.valid) {
        discard;
    }
    return 1.0;
}
