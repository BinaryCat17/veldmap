//! Columnar vector feature table ([`FeatureTable`]), typed attribute columns
//! ([`AttributeValue`], [`AttributeColumn`]), structured attribute filtering
//! ([`AttributeFilter`]), and 3D unit-sphere antimeridian-safe `rstar` spatial
//! indexing ([`FeatureSpatialIndex`]).

mod mutate;
mod spatial;
mod table;

pub use spatial::FeatureSpatialIndex;
pub use table::{
    AttributeColumn, AttributeFilter, AttributeType, AttributeValue, ColumnSchema, FeatureTable,
    FeatureTableBuilder, FeatureTableError,
};

#[cfg(test)]
#[path = "vector_tests.rs"]
mod tests;
