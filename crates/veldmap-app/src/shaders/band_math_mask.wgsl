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
    _pad0: u32,
};

@group(0) @binding(0) var<uniform> camera: CameraUniform;
@group(1) @binding(0) var<uniform> tile: ScratchMaskPatchUniform;
@group(2) @binding(0) var mask_tex: texture_2d<u32>;

@fragment
fn fs_mask_u8(in: VsOut) -> @location(0) u32 {
    if dot(in.normal, -in.world) <= 0.0 {
        discard;
    }

    let sample_uv = tile.uv_rect.xy + in.uv * tile.uv_rect.zw;
    let raw = load_nearest_u32(mask_tex, sample_uv);
    if tile.has_nodata != 0u && raw == tile.nodata_value {
        discard;
    }

    var masked: bool = false;
    if tile.qa_mode == QA_MODE_BITFIELD {
        masked = (raw & tile.qa_mask_bits) != 0u;
    } else {
        masked = raw < 32u && ((tile.qa_mask_bits & (1u << raw)) != 0u);
    }
    return select(0u, 1u, masked);
}
