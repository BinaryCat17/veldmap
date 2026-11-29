//! Spherical scene footprint framing (`FootprintBounds`, `frame_visit`).

use glam::DVec3;

use super::geodesy;

/// Spherical bounding circle around a set of geographic coordinates or rings.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FootprintBounds {
    pub lat: f64,
    pub lon: f64,
    /// Angular radius in degrees of arc (`1 deg ~ 111 km`).
    pub radius_deg: f64,
}

impl FootprintBounds {
    /// Great-circle angular separation in degrees between this bounding circle's
    /// center and `(lat_deg, lon_deg)`.
    pub fn separation_deg(&self, lat_deg: f64, lon_deg: f64) -> f64 {
        geodesy::separation((self.lat, self.lon), (lat_deg, lon_deg))
    }

    /// Conservative spherical pre-filter testing whether `(lat_deg, lon_deg)` can
    /// lie within `margin_m` metres of this bounding circle.
    pub fn might_intersect_point_m(&self, lat_deg: f64, lon_deg: f64, margin_m: f64) -> bool {
        if !lat_deg.is_finite()
            || !lon_deg.is_finite()
            || !self.radius_deg.is_finite()
            || self.radius_deg >= 90.0
        {
            return true;
        }
        // Conservative lower bound on WGS84 metres/deg (equatorial meridional ~110.574 km/deg).
        let margin_deg = margin_m.max(0.0) / 110_000.0 + 1e-4;
        self.separation_deg(lat_deg, lon_deg) <= self.radius_deg + margin_deg
    }

    /// Conservative spherical pre-filter testing whether the geographic bounding
    /// box `[south, north] × [west, east]` (with `east < west` wrapping across
    /// the antimeridian) can intersect this bounding circle expanded by
    /// `margin_deg`.
    pub fn might_intersect_bbox_deg(
        &self,
        south: f64,
        west: f64,
        north: f64,
        east: f64,
        margin_deg: f64,
    ) -> bool {
        if !south.is_finite()
            || !west.is_finite()
            || !north.is_finite()
            || !east.is_finite()
            || !self.radius_deg.is_finite()
            || self.radius_deg >= 90.0
            || south > north
        {
            return true;
        }
        let span = if (east - west).abs() >= 360.0 - 1e-9 {
            360.0
        } else {
            (east - west).rem_euclid(360.0)
        };
        let dlon_min = if span >= 360.0 - 1e-9 {
            0.0
        } else {
            let rel = (self.lon - west).rem_euclid(360.0);
            if rel <= span {
                0.0
            } else {
                (rel - span).min(360.0 - rel)
            }
        };
        let min_sep = if dlon_min == 0.0 {
            let clamped_lat = self.lat.clamp(south, north);
            (self.lat - clamped_lat).abs()
        } else if dlon_min < 90.0 {
            let opt_lat = if self.lat.abs() >= 89.999_9 {
                self.lat.signum() * 90.0
            } else {
                (self.lat.to_radians().tan() / dlon_min.to_radians().cos())
                    .atan()
                    .to_degrees()
            };
            let clamped_lat = opt_lat.clamp(south, north);
            geodesy::separation((self.lat, 0.0), (clamped_lat, dlon_min))
        } else {
            geodesy::separation((self.lat, 0.0), (south, dlon_min))
                .min(geodesy::separation((self.lat, 0.0), (north, dlon_min)))
        };
        min_sep <= self.radius_deg + margin_deg.max(0.0)
    }
}

/// Compute the spherical framing circle enclosing all `(lat, lon)` degree
/// coordinates emitted by `visit` in two streaming passes with zero heap
/// allocation, or `None` if empty.
pub(in crate::geo) fn frame_visit(
    mut visit: impl FnMut(&mut dyn FnMut(f64, f64)),
) -> Option<FootprintBounds> {
    let mut first: Option<(f64, f64)> = None;
    let mut sum = DVec3::ZERO;
    visit(&mut |lat, lon| {
        if first.is_none() {
            first = Some((lat, lon));
        }
        sum += geodesy::unit(lat, lon);
    });
    let first = first?;
    let (lat, lon) = if sum.length() > 1e-9 {
        geodesy::angles(sum.normalize())
    } else {
        first
    };
    let mut radius_deg = 0.0_f64;
    visit(&mut |p_lat, p_lon| {
        radius_deg = radius_deg.max(geodesy::separation((lat, lon), (p_lat, p_lon)));
    });

    Some(FootprintBounds {
        lat,
        lon: geodesy::unwind(0.0, lon),
        radius_deg,
    })
}

/// Compute the spherical framing circle enclosing an iterator of `(lat, lon)`
/// degree coordinates, or `None` if empty.
#[cfg(test)]
fn frame_coords(coords: impl Iterator<Item = (f64, f64)> + Clone) -> Option<FootprintBounds> {
    frame_visit(|emit| {
        for (lat, lon) in coords.clone() {
            emit(lat, lon);
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_coords_stays_on_the_seam() {
        let pts = [(10.0, 175.0), (10.0, -175.0), (20.0, -175.0), (20.0, 175.0)];
        let f = frame_coords(pts.iter().copied()).expect("coords have geometry");
        assert!((f.lat - 15.0).abs() < 0.2);
        assert!(f.lon.abs() > 179.0);
        assert!(f.radius_deg > 5.0 && f.radius_deg < 12.0);
    }

    #[test]
    fn frame_coords_of_nothing_is_none() {
        assert!(frame_coords(std::iter::empty()).is_none());
    }

    #[test]
    fn frame_coords_of_a_polar_ring_sits_on_the_pole() {
        let around: Vec<(f64, f64)> = (0..12)
            .map(|step| (80.0, -180.0 + f64::from(step) * 30.0))
            .collect();
        let f = frame_coords(around.iter().copied()).expect("ring has geometry");
        assert!(f.lat > 89.9);
        assert!((f.radius_deg - 10.0).abs() < 1e-6);
    }
}
