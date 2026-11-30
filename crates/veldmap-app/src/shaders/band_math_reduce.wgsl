// Fullscreen Epoch A scalar reduction pass for dual-epoch temporal diffing.
//
// Reads ONLY `scratch[0..N]` (up to 3 `R32Float` bands) plus optional `R8Uint`
// `SCL` mask from a non-overlapping read-only bind group `@group(0)` and writes
// the reduced scalar value into `scratch[N]` (`R32Float`, `blend: None`,
// `LoadOp::Load` over a quiet-NaN-cleared target), executing `discard;` when
// masked, uncovered, or singular so earlier scenes' valid pixels are preserved
// with zero read/write texture hazards under `wgpu` and `downlevel_defaults()`.

struct BandMathReduceUniform {
    /// 0 = (A-B)/(A+B), 1 = A-B, 2 = A/B, 4 = single-band passthrough (A).
    mode: u32,
    scl_mask_enabled: u32,
    scl_mask_bits: u32,
    nan_bits: u32,
};

@group(0) @binding(0) var band0_tex: texture_2d<f32>;
@group(0) @binding(1) var band1_tex: texture_2d<f32>;
@group(0) @binding(2) var band2_tex: texture_2d<f32>;
@group(0) @binding(3) var mask_tex: texture_2d<u32>;

@group(1) @binding(0) var<uniform> params: BandMathReduceUniform;

@fragment
fn fs_reduce(@builtin(position) frag_pos: vec4<f32>) -> @location(0) f32 {
    let px = vec2<i32>(i32(frag_pos.x), i32(frag_pos.y));

    if is_scl_masked(mask_tex, px, params.scl_mask_enabled, params.scl_mask_bits) {
        discard;
    }

    let res = eval_band_scalar(params.mode, band0_tex, band1_tex, px);
    if !res.valid {
        discard;
    }
    return res.value;
}
