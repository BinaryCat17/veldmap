// Fullscreen presentation of `Rgba8UnormSrgb` scratch slots onto the offscreen
// globe target (`Rgba8UnormSrgb`), decoupled from Band Math float/mask scratch
// targets and palette LUTs (only 2 bind groups).
//
// Modes:
// - `0` (`Rgba0Passthrough`): alpha-blend `rgba0_tex` with layer `opacity`
//   (multi-scene BandMath/TemporalDiff/DisplayMosaic & DemMosaic Normal/Slope/Aspect).
// - `1` (`Rgba0Multiply`): shadow-calibrated linear-light Multiply drape from
//   `rgba0_tex` (`src = Dst, dst = OneMinusSrcAlpha`, used by DemMosaic Hillshade Multiply).
// - `2` (`RgbaCrossFade`): 0%-bleed-through premultiplied-safe linear cross-fade
//   between `rgba0_tex` (Epoch A) and `rgba1_tex` (Epoch B) with `blend_t`.

const SCRATCH_PRESENT_RGBA0_PASSTHROUGH: u32 = 0u;
const SCRATCH_PRESENT_RGBA0_MULTIPLY: u32 = 1u;
const SCRATCH_PRESENT_RGBA_CROSS_FADE: u32 = 2u;

/// Neutral dark slate matte matching `band_math_common.wgsl` (IEC sRGB
/// `(0.11, 0.125, 0.157)` in linear light, straight alpha `0.58`).
const QA_MATTE_LINEAR_RGB: vec3<f32> = vec3<f32>(0.011612245, 0.014443844, 0.021219010);
const QA_MATTE_ALPHA: f32 = 0.58;

struct ScratchPresentUniform {
    mode: u32,
    opacity: f32,
    blend_t: f32,
    /// When non-zero (`Rgba0Passthrough` or `RgbaCrossFade` on scalar bakes),
    /// pixels whose baked alpha sits in `(0.001, 0.75)` (sentinel `128 / 255`)
    /// render as the neutral dark slate QA matte instead of raw baked RGB.
    qa_matte_sentinel: u32,
};

@group(0) @binding(0) var rgba0_tex: texture_2d<f32>;
@group(0) @binding(1) var rgba1_tex: texture_2d<f32>;

@group(1) @binding(0) var<uniform> params: ScratchPresentUniform;

fn load_rgba_safe(tex: texture_2d<f32>, px: vec2<i32>) -> vec4<f32> {
    let dims = vec2<i32>(textureDimensions(tex, 0));
    if px.x < 0 || px.y < 0 || px.x >= dims.x || px.y >= dims.y {
        return vec4<f32>(0.0, 0.0, 0.0, 0.0);
    }
    return textureLoad(tex, px, 0);
}

fn resolve_baked_qa_matte(c: vec4<f32>, sentinel_enabled: u32) -> vec4<f32> {
    if sentinel_enabled != 0u && c.a > 0.001 && c.a < 0.75 {
        return vec4<f32>(QA_MATTE_LINEAR_RGB, QA_MATTE_ALPHA);
    }
    return c;
}

fn cross_fade_straight(c0: vec4<f32>, c1: vec4<f32>, blend_t: f32) -> vec4<f32> {
    let t = clamp(blend_t, 0.0, 1.0);
    let p0 = vec4<f32>(c0.rgb * c0.a, c0.a);
    let p1 = vec4<f32>(c1.rgb * c1.a, c1.a);
    let out_p = mix(p0, p1, t);
    if out_p.a <= 0.001 {
        return vec4<f32>(0.0, 0.0, 0.0, 0.0);
    }
    return vec4<f32>(out_p.rgb / out_p.a, out_p.a);
}

@fragment
fn fs_present(@builtin(position) frag_pos: vec4<f32>) -> @location(0) vec4<f32> {
    let px = vec2<i32>(i32(frag_pos.x), i32(frag_pos.y));
    let opacity = clamp(params.opacity, 0.0, 1.0);
    if opacity <= 0.001 {
        discard;
    }

    if params.mode == SCRATCH_PRESENT_RGBA0_MULTIPLY {
        let c0 = load_rgba_safe(rgba0_tex, px);
        let alpha = c0.a * opacity;
        if alpha <= 0.001 {
            discard;
        }
        return vec4<f32>(c0.rgb * alpha, alpha);
    }

    var out_color: vec4<f32>;
    if params.mode == SCRATCH_PRESENT_RGBA_CROSS_FADE {
        let c0 = resolve_baked_qa_matte(load_rgba_safe(rgba0_tex, px), params.qa_matte_sentinel);
        let c1 = resolve_baked_qa_matte(load_rgba_safe(rgba1_tex, px), params.qa_matte_sentinel);
        out_color = cross_fade_straight(c0, c1, params.blend_t);
    } else {
        out_color = resolve_baked_qa_matte(load_rgba_safe(rgba0_tex, px), params.qa_matte_sentinel);
    }

    let alpha = out_color.a * opacity;
    if alpha <= 0.001 {
        discard;
    }
    return vec4<f32>(out_color.rgb, alpha);
}
