// Metal fast-math safe finiteness check via IEEE-754 exponent bitmask.

fn is_finite_f32(v: f32) -> bool {
    return (bitcast<u32>(v) & 0x7F800000u) != 0x7F800000u;
}
