//! Pure-`std` synchronous caller-buffered positioned I/O (`ByteSource`,
//! `BufferedByteReader`, `ObjectStore`, `IoError`) and opt-in test doubles
//! (`testing`, enabled under `#[cfg(test)]` or `feature = "test-support"`).

mod byte_source;
mod object_store;
#[cfg(any(test, feature = "test-support"))]
pub mod testing;

pub use byte_source::{BufferedByteReader, ByteSource, IoError};
pub use object_store::{ObjectStore, validate_object_key, validate_object_prefix};
