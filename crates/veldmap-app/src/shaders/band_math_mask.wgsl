// Nearest-neighbor QA mask warp-mesh rasterizer evaluating `QaMaskSchema`
// (`ClassIndexMask` for ESA `SCL` and `BitfieldMask` for Landsat `QA_PIXEL`
// / MODIS / S3 QA) directly against `R8Uint`/`R16Uint` input tiles and writing
// a boolean `R8Uint` scratch (`0u` = clear/uncovered, `1u` = masked).

const QA_MODE_CLASS_INDEX: u32 = 0u;
const QA_MODE_BITFIELD: u32 = 1u;

struct ScratchMaskPatchUniform {
    offset_eye: vec3<f32>,
    /// `0` = `ClassIndexMask` (`val < 32 && ((mask_bits & (1u << val)) != 0u)`),
    /// `1` = `BitfieldMask` (`(val & mask_bits) != 0u`).
    qa_mode: u32,
    uv_rect: vec4<f32>,
    qa_mask_bits: u32,
    has_nodata: u32,
    nodata_value: u32,
    /// `0` = exact nearest source texel (scientific scalar indices),
    /// `1` = 3x3 source-texel neighbor dilation (visual RGB composites).
    dilate_mask: u32,
};

@group(0) @binding(0) var<uniform> camera: CameraUniform;
@group(1) @binding(0) var<uniform> tile: ScratchMaskPatchUniform;
@group(2) @binding(0) var mask_tex: texture_2d<u32>;

fn eval_qa_sample_masked(raw: u32) -> bool {
    if tile.has_nodata != 0u && raw == tile.nodata_value {
        return false;
    }
    if tile.qa_mode == QA_MODE_BITFIELD {
        return (raw & tile.qa_mask_bits) != 0u;
    }
    return raw < 32u && ((tile.qa_mask_bits & (1u << raw)) != 0u);
}

@fragment
fn fs_mask_u8(in: VsOut) -> @location(0) u32 {
    if dot(in.normal, -in.world) <= 0.0 {
        discard;
    }

    let sample_uv = tile.uv_rect.xy + in.uv * tile.uv_rect.zw;
    let clamped_uv = clamp(sample_uv, vec2<f32>(0.0, 0.0), vec2<f32>(1.0, 1.0));
    let dims = vec2<i32>(textureDimensions(mask_tex, 0));
    let max_coord = max(dims - vec2<i32>(1, 1), vec2<i32>(0, 0));
    let center = clamp(
        vec2<i32>(floor(clamped_uv * vec2<f32>(dims))),
        vec2<i32>(0, 0),
        max_coord,
    );
    let raw = textureLoad(mask_tex, center, 0).r;
    if tile.has_nodata != 0u && raw == tile.nodata_value {
        discard;
    }

    if eval_qa_sample_masked(raw) {
        return 1u;
    }

    if tile.dilate_mask != 0u {
        for (var dy: i32 = -1; dy <= 1; dy = dy + 1) {
            for (var dx: i32 = -1; dx <= 1; dx = dx + 1) {
                if dx == 0 && dy == 0 {
                    continue;
                }
                let nc = clamp(center + vec2<i32>(dx, dy), vec2<i32>(0, 0), max_coord);
                let nraw = textureLoad(mask_tex, nc, 0).r;
                if eval_qa_sample_masked(nraw) {
                    return 1u;
                }
            }
        }
    }

    return 0u;
}
