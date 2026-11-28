// Shared 256-entry linear-light RGBA palette uniform block and LUT lookup.
// Shaders including this file must bind `var<uniform> palette: PaletteUniform;`.

struct PaletteUniform {
    /// 256-entry linear-light RGBA colormap or discrete class palette stops.
    entries: array<vec4<f32>, 256>,
};

/// Linearly interpolate `palette.entries` at normalized coordinate `t` in `[0, 1]`.
fn sample_palette_lut(t: f32) -> vec4<f32> {
    let scaled = clamp(t, 0.0, 1.0) * 255.0;
    let i0 = min(u32(floor(scaled)), 255u);
    let i1 = min(i0 + 1u, 255u);
    let f = scaled - f32(i0);
    return mix(palette.entries[i0], palette.entries[i1], f);
}
