//! Data-driven EO domain abstractions: [`QaMaskSchema`], [`SensorProfile`],
//! and [`ProductRecipe`].

mod qa;
mod registry;

pub use qa::{
    DEFAULT_LANDSAT_QA_PIXEL_MASK_BITS, DEFAULT_QA_DILATION_PX, DEFAULT_SENTINEL2_SCL_MASK_BITS,
    LANDSAT_QA_PIXEL_SNOW_BIT, MAX_QA_CLASS_INDEX, MAX_QA_DILATION_PX, QaBitDef, QaClassDef,
    QaMaskSchema, SENTINEL2_SCL_SNOW_ICE_BIT, clamp_qa_dilation_px,
};
pub use registry::{
    BandSpec, OPTICAL_BAND_ROLES, ProductRecipe, RecipeKind, SensorProfile, band_role_display_name,
    builtin_product_recipes, builtin_product_recipes_ref, builtin_qa_schemas_ref,
    builtin_sensor_profiles, builtin_sensor_profiles_ref, default_ndvi_recipe, find_product_recipe,
    find_sensor_profile, find_sensor_profile_by_collection, find_sensor_profile_by_platform,
    recipe_masks_snow_by_default,
};

#[cfg(test)]
#[path = "domain_tests.rs"]
mod tests;
