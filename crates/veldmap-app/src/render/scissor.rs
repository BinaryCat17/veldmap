//! Conservative projected-AABB screen-space scissor-rect calculation
//! ([`compute_patch_sets_scissor_rect`] and [`compute_band_math_scissor_rect`])
//! for multi-asset `BandMath` and dual-epoch temporal scratch passes.

use veldmap_core::geo::{Camera, Frame, WGS84};
use veldmap_core::glam::{DVec3, DVec4};

#[cfg(any(test, feature = "test-support"))]
use super::snapshot::DrawBandMathLayer;
use super::snapshot::WarpPatchSetRef;

/// Compute a conservative clamped screen-space scissor rectangle `[x, y, w, h]`
/// enclosing all visible patches across `patch_sets`, falling back to full
/// viewport `[0, 0, width, height]` whenever any projected sample has
/// `clip.w <= near`, straddles the ellipsoid horizon limb, or spans a wide
/// angular arc (`> 4°`), and returning `None` when the clamped scissor
/// rectangle is empty.
pub(super) fn compute_patch_sets_scissor_rect<'a>(
    camera: &Camera,
    width: u32,
    height: u32,
    patch_sets: impl IntoIterator<Item = WarpPatchSetRef<'a>>,
) -> Option<[u32; 4]> {
    if width == 0 || height == 0 {
        return None;
    }
    let full = [0, 0, width, height];
    let aspect = f64::from(width) / f64::from(height);
    let vp = camera.view_projection(aspect);
    let eye = camera.eye_ecef();
    let near_m = camera.height_m() * 0.5;
    let wf = f64::from(width);
    let hf = f64::from(height);

    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    let mut any_sample = false;

    let mut visit_patch = |frame: &Frame, img_w: u32, img_h: u32, cell_rect: [f64; 4]| -> bool {
        let inv_w = 1.0 / f64::from(img_w.max(1));
        let inv_h = 1.0 / f64::from(img_h.max(1));
        let fx0 = (cell_rect[0] * inv_w).clamp(0.0, 1.0);
        let fy0 = (cell_rect[1] * inv_h).clamp(0.0, 1.0);
        let fx1 = (cell_rect[2] * inv_w).clamp(0.0, 1.0);
        let fy1 = (cell_rect[3] * inv_h).clamp(0.0, 1.0);

        let mut lat_lo = f64::INFINITY;
        let mut lat_hi = f64::NEG_INFINITY;
        let mut lon_lo = f64::INFINITY;
        let mut lon_hi = f64::NEG_INFINITY;

        // Project a 3x3 grid across the cell (4 corners + 4 edge midpoints + center)
        // to capture ellipsoid curvature and horizon-limb straddling cleanly.
        for iy in 0..=2 {
            let fy = fy0 + (fy1 - fy0) * (f64::from(iy) * 0.5);
            for ix in 0..=2 {
                let fx = fx0 + (fx1 - fx0) * (f64::from(ix) * 0.5);
                let (lat, lon) = frame.geodetic(fx, fy);
                if !lat.is_finite() || !lon.is_finite() {
                    return false;
                }
                lat_lo = lat_lo.min(lat);
                lat_hi = lat_hi.max(lat);
                lon_lo = lon_lo.min(lon);
                lon_hi = lon_hi.max(lon);

                let (ecef, normal) = WGS84.surface_ecef_and_normal(lat, lon);
                let rel: DVec3 = ecef - eye;
                // Back-hemisphere / horizon limb straddle -> fall back to full target.
                if normal.dot(-rel) <= 0.0 {
                    return false;
                }
                let clip = vp * DVec4::new(rel.x, rel.y, rel.z, 1.0);
                if !clip.w.is_finite() || clip.w <= near_m {
                    return false;
                }
                let ndc_x = clip.x / clip.w;
                let ndc_y = clip.y / clip.w;
                if !ndc_x.is_finite() || !ndc_y.is_finite() {
                    return false;
                }
                let sx = (ndc_x * 0.5 + 0.5) * wf;
                let sy = (0.5 - ndc_y * 0.5) * hf;
                min_x = min_x.min(sx);
                max_x = max_x.max(sx);
                min_y = min_y.min(sy);
                max_y = max_y.max(sy);
                any_sample = true;
            }
        }
        // Wide angular cells (>4 deg) can curve outside a 3x3 sample AABB.
        if (lat_hi - lat_lo) > 4.0 || (lon_hi - lon_lo) > 4.0 {
            return false;
        }
        true
    };

    for set in patch_sets {
        for patch in set.patches {
            if !visit_patch(
                set.frame,
                set.image_width,
                set.image_height,
                patch.cell_rect,
            ) {
                return Some(full);
            }
        }
    }

    if !any_sample {
        return None;
    }

    // Pad conservatively by 2 physical pixels to cover sub-pixel triangle edges.
    let x0 = (min_x.floor() - 2.0).clamp(0.0, wf) as u32;
    let y0 = (min_y.floor() - 2.0).clamp(0.0, hf) as u32;
    let x1 = (max_x.ceil() + 2.0).clamp(0.0, wf) as u32;
    let y1 = (max_y.ceil() + 2.0).clamp(0.0, hf) as u32;
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some([x0, y0, x1 - x0, y1 - y0])
}

/// Compute a conservative clamped screen-space scissor rectangle `[x, y, w, h]`
/// enclosing all visible patches of `bm`.
#[cfg(any(test, feature = "test-support"))]
pub fn compute_band_math_scissor_rect(
    camera: &Camera,
    width: u32,
    height: u32,
    bm: &DrawBandMathLayer,
) -> Option<[u32; 4]> {
    compute_patch_sets_scissor_rect(camera, width, height, bm.active_warp_patch_sets(false))
}

/// Resolve the final swipe-intersected screen-space scissor rectangle for any
/// scratch-backed overlay layer, returning `None` if `opacity <= 0.001`,
/// `!ready`, projected bounds are empty, or the swipe curtain excludes it.
#[expect(
    clippy::too_many_arguments,
    reason = "internal scissor prelude shared across all scratch-backed overlay layers"
)]
pub(super) fn resolve_overlay_scissor<'a>(
    camera: &Camera,
    width: u32,
    height: u32,
    swipe: Option<super::swipe::ResolvedSwipe>,
    layer_id: u64,
    opacity: f32,
    ready: bool,
    patch_sets: impl IntoIterator<Item = WarpPatchSetRef<'a>>,
) -> Option<[u32; 4]> {
    let half_clip = match swipe {
        Some(sw) => Some(sw.scissor_for_layer(layer_id, width, height)?),
        None => None,
    };
    resolve_overlay_scissor_with_clip(camera, width, height, half_clip, opacity, ready, patch_sets)
}

/// Resolve the final screen-space scissor rectangle for a scratch-backed
/// overlay (or one half of an intra-layer epoch swipe), intersecting the
/// conservative projected AABB of `patch_sets` with an optional `clip_scissor`.
pub(super) fn resolve_overlay_scissor_with_clip<'a>(
    camera: &Camera,
    width: u32,
    height: u32,
    clip_scissor: Option<[u32; 4]>,
    opacity: f32,
    ready: bool,
    patch_sets: impl IntoIterator<Item = WarpPatchSetRef<'a>>,
) -> Option<[u32; 4]> {
    if opacity <= 0.001 || !ready {
        return None;
    }
    let projected = compute_patch_sets_scissor_rect(camera, width, height, patch_sets)?;
    match clip_scissor {
        Some(clip) => super::swipe::intersect_scissor_rects(projected, clip),
        None => Some(projected),
    }
}
