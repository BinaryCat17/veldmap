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

struct ScratchPresentUniform {
    mode: u32,
    opacity: f32,
    blend_t: f32,
    _pad0: u32,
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
        let c0 = load_rgba_safe(rgba0_tex, px);
        let c1 = load_rgba_safe(rgba1_tex, px);
        out_color = cross_fade_straight(c0, c1, params.blend_t);
    } else {
        out_color = load_rgba_safe(rgba0_tex, px);
    }

    let alpha = out_color.a * opacity;
    if alpha <= 0.001 {
        discard;
    }
    return vec4<f32>(out_color.rgb, alpha);
}
