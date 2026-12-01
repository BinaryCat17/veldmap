//! Data-driven EO domain abstractions: [`QaMaskSchema`], [`SensorProfile`],
//! [`ProductRecipe`], and [`DomainPack`].
//!
//! Permanently `serde`-free in `veldmap-core`; canonical `serde` wire DTOs
//! live once in `veldmap-storage::wire`.

mod qa;
mod registry;

pub use qa::{
    DEFAULT_LANDSAT_QA_PIXEL_MASK_BITS, DEFAULT_SENTINEL2_SCL_MASK_BITS, MAX_QA_CLASS_INDEX,
    QaBitDef, QaClassDef, QaMaskSchema,
};
pub use registry::{
    BandSpec, DomainPack, OPTICAL_BAND_ROLES, ProductRecipe, RecipeKind, SensorProfile,
    band_role_display_name, builtin_domain_packs, builtin_domain_packs_ref,
    builtin_product_recipes, builtin_product_recipes_ref, builtin_qa_schemas_ref,
    builtin_sensor_profiles, builtin_sensor_profiles_ref, default_ndvi_recipe, find_domain_pack,
    find_product_recipe, find_sensor_profile, find_sensor_profile_by_collection,
    find_sensor_profile_by_platform,
};

#[cfg(test)]
#[path = "domain_tests.rs"]
mod tests;
