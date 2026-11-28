// Shared globe camera uniform block bound at `@group(0) @binding(0)`.

struct CameraUniform {
    /// Rotation-only Reverse-Z infinite perspective view-projection matrix
    /// (operating on eye-relative ECEF coordinates in metres).
    view_proj: mat4x4<f32>,
    /// Adaptive graticule spacing in degrees (evenly divides 90 deg).
    grid_step_deg: f32,
    /// Procedural graticule half-width in physical pixels (HiDPI-scaled).
    grid_width_px: f32,
    /// Polar cap stereographic disk scale `tan((90 - 85.05112878) / 2)`.
    polar_r_cap: f32,
    _pad0: f32,
};
