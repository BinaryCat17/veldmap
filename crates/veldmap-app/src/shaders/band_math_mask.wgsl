// Nearest-neighbor QA mask warp-mesh rasterizer evaluating `QaMaskSchema`
// (`ClassIndexMask` for ESA `SCL` and `BitfieldMask` for Landsat `QA_PIXEL`
// / MODIS / S3 QA) directly against guttered (`gutter = 2`) `R8Uint`/`R16Uint`
// input tiles and writing a tri-state `R8Uint` scratch:
// - `0u`: clear / uncovered,
// - `1u`: swath-border NoData / Fill (excluded from dilation & scalar matte),
// - `2u`: in-footprint QA-masked scene class or native-resolution dilated halo.

const QA_MODE_CLASS_INDEX: u32 = 0u;
const QA_MODE_BITFIELD: u32 = 1u;

const QA_MASK_CLEAR: u32 = 0u;
const QA_MASK_NODATA: u32 = 1u;
const QA_MASK_IN_FOOTPRINT: u32 = 2u;

struct ScratchMaskPatchUniform {
    offset_eye: vec3<f32>,
    /// `0` = `ClassIndexMask` (`val < 32 && ((mask_bits & (1u << val)) != 0u)`),
    /// `1` = `BitfieldMask` (`(val & mask_bits) != 0u`).
    qa_mode: u32,
    uv_rect: vec4<f32>,
    qa_mask_bits: u32,
    has_nodata: u32,
    nodata_value: u32,
    /// Native-resolution (`carrier_level == 0`) dilation radius in QA texels
    /// (`0`, `1`, or `2`); always `0` on coarse overview levels (`carrier_level > 0`).
    dilate_radius_px: u32,
    /// Subset of `qa_mask_bits` eligible for dilation and in-footprint scalar
    /// matte (strips swath-border `SCL = 0` / Landsat Fill bit `0`).
    dilate_mask_bits: u32,
    /// Border gutter width in QA texels (`0`, `1`, or `2`).
    gutter: u32,
    /// Valid interior tile width in QA texels (excluding gutters).
    valid_w: u32,
    /// Valid interior tile height in QA texels (excluding gutters).
    valid_h: u32,
};

@group(0) @binding(0) var<uniform> camera: CameraUniform;
@group(1) @binding(0) var<uniform> tile: ScratchMaskPatchUniform;
@group(2) @binding(0) var mask_tex: texture_2d<u32>;

fn eval_qa_bits(raw: u32, bits: u32) -> bool {
    if tile.has_nodata != 0u && raw == tile.nodata_value {
        return false;
    }
    if tile.qa_mode == QA_MODE_BITFIELD {
        return (raw & bits) != 0u;
    }
    return raw < 32u && ((bits & (1u << raw)) != 0u);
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
    // Clamp `center` strictly to the interior valid tile rect
    // `[gutter, gutter + valid - 1]` so exact `in.uv == 0.0 / 1.0` seam
    // fragments never round 1 texel into the gutter ring, while dilated
    // neighbor offsets `nc` below still read freely across `[0, max_coord]`.
    let g = i32(tile.gutter);
    let min_valid = clamp(vec2<i32>(g, g), vec2<i32>(0, 0), max_coord);
    let max_valid = clamp(
        vec2<i32>(
            g + max(i32(tile.valid_w) - 1, 0),
            g + max(i32(tile.valid_h) - 1, 0),
        ),
        min_valid,
        max_coord,
    );
    let center = clamp(
        vec2<i32>(floor(clamped_uv * vec2<f32>(dims))),
        min_valid,
        max_valid,
    );
    let raw = textureLoad(mask_tex, center, 0).r;
    if tile.has_nodata != 0u && raw == tile.nodata_value {
        discard;
    }

    if eval_qa_bits(raw, tile.dilate_mask_bits) {
        return QA_MASK_IN_FOOTPRINT;
    }
    if eval_qa_bits(raw, tile.qa_mask_bits) {
        return QA_MASK_NODATA;
    }

    let radius = i32(min(tile.dilate_radius_px, 2u));
    if radius > 0 && tile.dilate_mask_bits != 0u {
        for (var dy: i32 = -radius; dy <= radius; dy = dy + 1) {
            for (var dx: i32 = -radius; dx <= radius; dx = dx + 1) {
                if dx == 0 && dy == 0 {
                    continue;
                }
                let nc = clamp(center + vec2<i32>(dx, dy), vec2<i32>(0, 0), max_coord);
                let nraw = textureLoad(mask_tex, nc, 0).r;
                if eval_qa_bits(nraw, tile.dilate_mask_bits) {
                    return QA_MASK_IN_FOOTPRINT;
                }
            }
        }
    }

    return QA_MASK_CLEAR;
}
