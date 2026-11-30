// Metal fast-math safe finiteness check via IEEE-754 exponent bitmask and
// shared sRGB transfer helper.

fn is_finite_f32(v: f32) -> bool {
    return (bitcast<u32>(v) & 0x7F800000u) != 0x7F800000u;
}

/// IEC 61966-2-1 sRGB-to-linear transfer function for a single channel in `[0, 1]`.
fn srgb_to_linear_channel(c: f32) -> f32 {
    let s = clamp(c, 0.0, 1.0);
    return select(s / 12.92, pow((s + 0.055) / 1.055, 2.4), s > 0.04045);
}
