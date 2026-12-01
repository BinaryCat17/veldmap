//! WGS84 geodesy, map projections, CRS/WKT catalog, Karney geodesics,
//! georeference bindings, MGRS indexing, nadir globe camera, frustum culling,
//! chord sagitta helpers, vector shapes, and footprint framing.

mod binding;
mod camera;
mod coords;
mod crs;
mod cull;
mod footprint;
mod geodesic;
mod geodesy;
mod geojson;
mod mgrs;
pub(crate) mod sag;
mod shapes;
mod vector;
mod wkb;

pub use binding::{
    ExportCrs, Frame, FrameExportGeoref, PixelGeoSample, SingletonAxisPolicy, Tie, TieGrid,
    shift_pixel_affine_origin,
};
pub use camera::{Camera, MIN_HEIGHT_M, ZOOM_PER_CLICK};
pub use coords::{LocationKind, ParseLocationError, ParsedLocation, parse_location};
pub use crs::{
    CrsError, CrsPreset, CrsSpec, CrsTextKind, CustomTmParams, Datum, DatumPreset, DatumWarning,
    HelmertConvention, KRASOVSKY, LinearUnit, PULKOVO_1942, Proj4Projection, Projection, System,
    US_SURVEY_FOOT_M, WEB_MERCATOR_LIMIT_DEG, WGS84_DATUM, WGS84_GEOG_WKT1, builtin_crs_presets,
    ellipsoid_from_epsg, known_datum_from_code, search_crs_presets, trim_crs_text,
    web_mercator_lat_deg,
};
pub use cull::{Ball, CullFrustum};
pub use footprint::FootprintBounds;
pub use geodesic::{
    GeodesicPolygonMeasurement, PlanarAreaWarning, PlanarPolygonMeasurement,
    geodesic_geometry_area_m2, planar_geometry_area_m2, planar_polygon_measurement,
    planar_polyline_length_m, planar_ring_perimeter_and_area, planar_ring_signed_area_units2,
    planar_wgs84_polygon_measurement, polygon_area_m2, polyline_length_m, ring_perimeter_and_area,
};
pub(crate) use geodesy::{EQUATORIAL_CIRCUMFERENCE_M, unwind as unwind_lon_deg};
pub use geodesy::{Ellipsoid, Geodetic, SEMI_MAJOR_M, WGS84};
pub use geojson::{
    DEFAULT_VECTOR_MAX_CHORD_DEG, GeoJsonError, GeoJsonFeature, GeoJsonFeatureCollection,
    GeoJsonGeometry, MAX_GEOJSON_BYTES, MAX_LINE_VERTICES, MAX_MESH_TRIANGLES, MAX_POINT_VERTICES,
    VectorCluster, VectorMesh, VectorMeshTruncation, VectorVertex,
    export_geojson_feature_collection, export_geojson_geometry, export_wkt_geometry,
    geojson_geometry_to_value, parse_geojson, parse_geojson_geometry_value, resolve_feature_ids,
};
pub use mgrs::{format_wgs84_to_mgrs, mgrs_tile_geo_bounds, wgs84_to_mgrs_tile};
pub use shapes::{GeoPoint, Polygon, Ring};
pub use vector::{
    AttributeColumn, AttributeFilter, AttributeType, AttributeValue, ColumnSchema,
    FeatureSpatialIndex, FeatureTable, FeatureTableBuilder, FeatureTableError,
};
pub use wkb::{
    MAX_WKB_COORDS, MAX_WKB_DEPTH, WkbError, decode_wkb, decode_wkb_with_crs,
    decode_wkb_with_transform, encode_wkb, encode_wkb_with_crs, encode_wkb_with_transform,
    wkb_raw_bbox,
};

/// Local WGS84 surface distance approximation in metres for unit test error assertions.
#[cfg(test)]
fn ground_m(first: (f64, f64), second: (f64, f64)) -> f64 {
    let lat = ((first.0 + second.0) / 2.0).to_radians();
    let per_lat = 111_132.92 - 559.82 * (2.0 * lat).cos();
    let per_lon = 111_412.84 * lat.cos() - 93.5 * (3.0 * lat).cos();
    let dlon = geodesy::unwind(0.0, first.1 - second.1);
    ((first.0 - second.0) * per_lat).hypot(dlon * per_lon)
}
