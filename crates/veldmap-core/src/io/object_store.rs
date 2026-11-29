//! Narrow synchronous key-addressed [`ObjectStore`] seam and path-traversal-safe
//! key validation helpers for multi-file and chunked raster containers.

use std::sync::Arc;

use crate::sync::CancelToken;

use super::{ByteSource, IoError};

/// Validate a relative [`ObjectStore`] object key, rejecting empty keys,
/// leading/trailing slashes, empty path segments (`//`), backslashes, NUL
/// bytes, Windows drive prefixes (`C:`), and `.` / `..` traversal segments.
pub fn validate_object_key(key: &str) -> Result<&str, IoError> {
    if key.is_empty() {
        return Err(IoError::InvalidInput(
            "object key must not be empty".to_owned(),
        ));
    }
    if key.starts_with('/') || key.ends_with('/') {
        return Err(IoError::InvalidInput(format!(
            "object key '{key}' must be relative without leading or trailing '/'"
        )));
    }
    if key
        .bytes()
        .any(|b| b == 0 || b == b'\\' || b.is_ascii_control())
    {
        return Err(IoError::InvalidInput(format!(
            "object key '{key}' contains forbidden control or backslash characters"
        )));
    }
    for segment in key.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(IoError::InvalidInput(format!(
                "object key '{key}' contains invalid path segment '{segment}'"
            )));
        }
        if segment.contains(':') {
            return Err(IoError::InvalidInput(format!(
                "object key '{key}' contains forbidden ':' in segment '{segment}'"
            )));
        }
    }
    Ok(key)
}

/// Validate an [`ObjectStore::list_prefix`] prefix (allowing `""` for the store
/// root or a relative `/`-separated prefix without traversal segments).
pub fn validate_object_prefix(prefix: &str) -> Result<&str, IoError> {
    if prefix.is_empty() {
        return Ok("");
    }
    let trimmed = prefix.strip_suffix('/').unwrap_or(prefix);
    validate_object_key(trimmed)?;
    Ok(prefix)
}

/// Narrow synchronous, thread-safe key/path-addressed object reader seam for
/// multi-file and chunked raster containers (local directories, Sentinel-2
/// `.SAFE`, and cloud-native Zarr stores).
///
/// Implementations live in `veldmap-storage` (`LocalObjectStore`) and
/// `veldmap-net` (`HttpObjectStore`), keeping horizontal dependencies between
/// middle crates strictly zero.
pub trait ObjectStore: Send + Sync {
    /// Return `true` when object reads traverse a high-latency remote transport
    /// (such as HTTP/S3).
    fn is_remote(&self) -> bool {
        false
    }

    /// Read the complete object at relative `key` up to `max_bytes`, returning
    /// `Ok(None)` when the object does not exist.
    fn get(
        &self,
        key: &str,
        max_bytes: usize,
        cancel: &CancelToken,
    ) -> Result<Option<Vec<u8>>, IoError>;

    /// Read up to `len` bytes starting at `offset` from the object at relative
    /// `key`, returning `Ok(None)` when the object does not exist.
    fn get_range(
        &self,
        key: &str,
        offset: u64,
        len: usize,
        cancel: &CancelToken,
    ) -> Result<Option<Vec<u8>>, IoError>;

    /// List relative `/`-separated object keys beneath `prefix` in deterministic
    /// sorted order.
    fn list_prefix(&self, prefix: &str, cancel: &CancelToken) -> Result<Vec<String>, IoError>;

    /// Open a positioned [`ByteSource`] over the object at relative `key`,
    /// returning `Ok(None)` when the object does not exist.
    fn open_byte_source(
        &self,
        key: &str,
        cancel: &CancelToken,
    ) -> Result<Option<Arc<dyn ByteSource>>, IoError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_object_key_accepts_relative_paths_and_rejects_traversal() {
        for good in ["zarr.json", "B04/c/0/0", "GRANULE/L2A/IMG_DATA/B04.tif"] {
            assert_eq!(validate_object_key(good).expect("valid key"), good);
        }
        for bad in [
            "",
            "/etc/passwd",
            "a/",
            "a//b",
            "../secret",
            "a/../b",
            "a/./b",
            "a\\b",
            "C:/windows",
            "a\0b",
            "a\nb",
        ] {
            assert!(
                matches!(validate_object_key(bad), Err(IoError::InvalidInput(_))),
                "expected InvalidInput for {bad:?}"
            );
        }

        assert_eq!(validate_object_prefix("").expect("root prefix"), "");
        assert_eq!(
            validate_object_prefix("measurements/").expect("dir prefix"),
            "measurements/"
        );
        assert!(validate_object_prefix("../escape/").is_err());
    }
}
