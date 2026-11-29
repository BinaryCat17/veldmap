//! Polygon-to-reference-grid projection, scanline pixel-center-in-polygon
//! rasterization (delegating to [`crate::layers::eval::ProjectedPolygonMask`]),
//! and geographic point-in-polygon hit testing for linked globe↔chart selection.

use veldmap_core::geo::{
    Frame, GeoJsonFeatureCollection, GeoJsonGeometry, GeoPoint, polygon_area_m2,
    resolve_feature_ids,
};
use veldmap_raster::PixelRect;

use crate::layers::eval::ProjectedPolygonMask;

use super::types::AoiPolygonInfo;

/// One AOI feature (single `Polygon` or `MultiPolygon`) projected onto the
/// canonical reference raster grid (`bands[0]`).
#[derive(Clone, Debug)]
pub(crate) struct ProjectedAoiPolygon {
    pub(crate) polygon_index: usize,
    pub(crate) bounds: PixelRect,
    mask: ProjectedPolygonMask,
}

impl ProjectedAoiPolygon {
    /// Invoke `visit(px, py)` for every pixel inside `chunk_rect` whose center
    /// `(px + 0.5, py + 0.5)` falls inside any exterior ring and outside all
    /// interior holes of that part.
    pub(crate) fn for_each_covered_pixel(
        &self,
        chunk_rect: PixelRect,
        visit: impl FnMut(u32, u32),
    ) {
        self.mask.for_each_covered_pixel(chunk_rect, visit);
    }
}

/// Extract all polygon / multi-polygon features from `collection` with
/// deterministic RFC 7946 `Feature.id` / numeric `properties.id` / index
/// fallback identifiers and exact Karney WGS84 geodesic areas.
pub(crate) fn extract_aoi_polygons(collection: &GeoJsonFeatureCollection) -> Vec<AoiPolygonInfo> {
    let resolved_ids = resolve_feature_ids(&collection.features);
    let mut out = Vec::new();
    for (idx, feature) in collection.features.iter().enumerate() {
        let area_m2 = match &feature.geometry {
            GeoJsonGeometry::Polygon(p) => polygon_area_m2(p),
            GeoJsonGeometry::MultiPolygon(ps) => ps.iter().map(polygon_area_m2).sum(),
            _ => continue,
        };
        let id = resolved_ids
            .get(idx)
            .cloned()
            .unwrap_or_else(|| format!("feature_{idx}"));
        let name = feature
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(|| id.clone(), str::to_owned);
        out.push(AoiPolygonInfo {
            polygon_index: out.len(),
            id,
            name,
            area_m2,
            geometry: feature.geometry.clone(),
        });
    }
    out
}

/// Project one [`AoiPolygonInfo`] into continuous pixel coordinates on the
/// canonical reference raster `(frame, width, height)` and compute its clamped
/// integer bounding box (`None` when the polygon does not intersect the raster).
pub(crate) fn project_aoi_polygon_to_grid(
    poly_info: &AoiPolygonInfo,
    frame: &Frame,
    width: u32,
    height: u32,
) -> Option<ProjectedAoiPolygon> {
    let mask = ProjectedPolygonMask::from_geometry(&poly_info.geometry, frame, width, height)?;
    Some(ProjectedAoiPolygon {
        polygon_index: poly_info.polygon_index,
        bounds: mask.bounds,
        mask,
    })
}

/// Geographic point-in-polygon test (in WGS84 `(lon, lat)` space with interior
/// hole subtraction) used for clicking a parcel on the globe to highlight/select
/// it in the Analytics chart and table.
pub(crate) fn point_in_geo_geometry(geom: &GeoJsonGeometry, pt: GeoPoint) -> bool {
    geom.contains_point(pt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use veldmap_core::geo::{GeoJsonFeature, Polygon, Projection, Ring};

    #[test]
    fn pixel_center_rasterizer_subtracts_interior_hole() {
        // 10x10 UTM raster at 10 m/px: x in [500_000, 500_100], y in [5_000_000, 5_000_100].
        let proj = Projection::from_epsg(32637).expect("UTM 37N");
        let affine = [10.0, 0.0, 500_000.0, 0.0, -10.0, 5_000_100.0];
        let frame = Frame::from_pixel_affine(proj, affine, 10, 10).expect("valid frame");

        let pt = |px: f64, py: f64| {
            let (lat, lon) = frame.geodetic(px / 10.0, py / 10.0);
            GeoPoint::new(lat, lon)
        };
        // Exterior covers pixels [1..9) x [1..9) = 64 pixels.
        // Hole covers pixels [3..7) x [3..7) = 16 pixels.
        // Expected net covered pixels = 48.
        let exterior = Ring {
            points: vec![pt(1.0, 1.0), pt(9.0, 1.0), pt(9.0, 9.0), pt(1.0, 9.0)],
        };
        let hole = Ring {
            points: vec![pt(3.0, 3.0), pt(7.0, 3.0), pt(7.0, 7.0), pt(3.0, 7.0)],
        };
        let geom = GeoJsonGeometry::Polygon(Polygon {
            exterior,
            holes: vec![hole],
        });
        let col = GeoJsonFeatureCollection {
            features: vec![GeoJsonFeature::new(Some("parcel".into()), geom).with_id("P-1")],
        };
        let polys = extract_aoi_polygons(&col);
        assert_eq!(polys.len(), 1);
        assert_eq!(polys[0].id, "P-1");
        let projected = project_aoi_polygon_to_grid(&polys[0], &frame, 10, 10).expect("intersects");

        let mut covered = Vec::new();
        projected.for_each_covered_pixel(PixelRect::new(0, 0, 10, 10), |px, py| {
            covered.push((px, py));
        });
        assert_eq!(covered.len(), 48);
        assert!(!covered.contains(&(4, 4)));
        assert!(covered.contains(&(2, 2)));
        assert!(covered.contains(&(8, 8)));
    }

    #[test]
    fn point_in_geo_ring_handles_antimeridian_without_antipode_false_positive() {
        let poly = GeoJsonGeometry::Polygon(Polygon {
            exterior: Ring {
                points: vec![
                    GeoPoint::new(-5.0, 178.0),
                    GeoPoint::new(-5.0, -178.0),
                    GeoPoint::new(5.0, -178.0),
                    GeoPoint::new(5.0, 178.0),
                ],
            },
            holes: Vec::new(),
        });
        assert!(point_in_geo_geometry(&poly, GeoPoint::new(0.0, 179.0)));
        assert!(point_in_geo_geometry(&poly, GeoPoint::new(0.0, -179.0)));
        assert!(
            !point_in_geo_geometry(&poly, GeoPoint::new(0.0, 0.0)),
            "antipodal point at lon=0 must not falsely hit antimeridian polygon"
        );
        assert!(!point_in_geo_geometry(&poly, GeoPoint::new(10.0, 179.0)));
    }
}
