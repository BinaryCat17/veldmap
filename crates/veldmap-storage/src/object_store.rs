//! Local filesystem [`ObjectStore`] implementation ([`LocalObjectStore`])
//! rooted at a validated directory with strict path-traversal rejection and
//! non-mmap positioned [`LocalFileSource`] reads.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use veldmap_core::io::{
    ByteSource, IoError, ObjectStore, validate_object_key, validate_object_prefix,
};
use veldmap_core::sync::CancelToken;

use crate::StorageError;
use crate::file_source::{LocalFileSource, read_regular_file_bytes_limited};

/// Local directory-rooted [`ObjectStore`] for multi-file datasets (e.g.,
/// Sentinel-2 `.SAFE` folders, local Zarr directories, or multi-band scenes).
///
/// Enforces relative key validation via [`validate_object_key`] and regular-file
/// checks so object keys cannot escape the root directory or block on FIFOs.
#[derive(Clone, Debug)]
pub struct LocalObjectStore {
    root: PathBuf,
}

impl LocalObjectStore {
    /// Open an existing directory at `root` as a [`LocalObjectStore`].
    pub fn open(root: impl AsRef<Path>) -> Result<Self, StorageError> {
        let path = root.as_ref();
        let meta = std::fs::metadata(path)?;
        if !meta.is_dir() {
            return Err(StorageError::InvalidPath(format!(
                "'{}' is not a directory",
                path.display()
            )));
        }
        Ok(Self {
            root: path.to_path_buf(),
        })
    }

    /// Borrow the root directory path.
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn resolve_key(&self, key: &str) -> Result<PathBuf, IoError> {
        let valid = validate_object_key(key)?;
        let mut path = self.root.clone();
        let mut missing = false;
        for segment in valid.split('/') {
            path.push(segment);
            if missing {
                continue;
            }
            match std::fs::symlink_metadata(&path) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    return Err(IoError::InvalidInput(format!(
                        "object key '{key}' traverses a symlink"
                    )));
                }
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    missing = true;
                }
                Err(err) => return Err(IoError::Io(err)),
            }
        }
        Ok(path)
    }
}

fn map_storage_err_to_io(err: StorageError) -> IoError {
    match err {
        StorageError::Cancelled => IoError::Cancelled,
        StorageError::Io(io_err) => IoError::Io(io_err),
        StorageError::InvalidPath(msg) => IoError::InvalidInput(msg),
        StorageError::FileTooLarge { path, limit_bytes } => {
            IoError::InvalidInput(format!("file '{path}' exceeds {limit_bytes} B limit"))
        }
        other => IoError::InvalidInput(other.to_string()),
    }
}

fn collect_files_recursive(
    root: &Path,
    dir: &Path,
    rel_prefix: &str,
    filter_prefix: &str,
    cancel: &CancelToken,
    out: &mut Vec<String>,
) -> Result<(), IoError> {
    if cancel.is_cancelled() {
        return Err(IoError::Cancelled);
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(IoError::Io(err)),
    };
    for entry in entries {
        if cancel.is_cancelled() {
            return Err(IoError::Cancelled);
        }
        let entry = entry.map_err(IoError::Io)?;
        let file_type = entry.file_type().map_err(IoError::Io)?;
        // Skip symlinks to prevent directory traversal loops or escaping `root`.
        if file_type.is_symlink() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let rel = if rel_prefix.is_empty() {
            name
        } else {
            format!("{rel_prefix}/{name}")
        };
        if file_type.is_dir() {
            let dir_with_slash = format!("{rel}/");
            let could_match = filter_prefix.is_empty()
                || dir_with_slash.starts_with(filter_prefix)
                || filter_prefix.starts_with(&dir_with_slash);
            if could_match {
                let child = root.join(&rel);
                collect_files_recursive(root, &child, &rel, filter_prefix, cancel, out)?;
            }
        } else if file_type.is_file() && rel.starts_with(filter_prefix) {
            out.push(rel);
        }
    }
    Ok(())
}

impl ObjectStore for LocalObjectStore {
    fn is_remote(&self) -> bool {
        false
    }

    fn get(
        &self,
        key: &str,
        max_bytes: usize,
        cancel: &CancelToken,
    ) -> Result<Option<Vec<u8>>, IoError> {
        if cancel.is_cancelled() {
            return Err(IoError::Cancelled);
        }
        let path = self.resolve_key(key)?;
        match read_regular_file_bytes_limited(&path, max_bytes as u64) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(StorageError::Io(err)) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(map_storage_err_to_io(err)),
        }
    }

    fn get_range(
        &self,
        key: &str,
        offset: u64,
        len: usize,
        cancel: &CancelToken,
    ) -> Result<Option<Vec<u8>>, IoError> {
        if cancel.is_cancelled() {
            return Err(IoError::Cancelled);
        }
        let path = self.resolve_key(key)?;
        let src = match LocalFileSource::open(&path) {
            Ok(src) => src,
            Err(StorageError::Io(err)) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(map_storage_err_to_io(err)),
        };
        if len == 0 || offset >= src.len() {
            return Ok(Some(Vec::new()));
        }
        let avail = (src.len() - offset).min(len as u64) as usize;
        let mut buf = vec![0u8; avail];
        src.read_exact_at(offset, &mut buf, cancel)?;
        Ok(Some(buf))
    }

    fn list_prefix(&self, prefix: &str, cancel: &CancelToken) -> Result<Vec<String>, IoError> {
        if cancel.is_cancelled() {
            return Err(IoError::Cancelled);
        }
        let prefix = validate_object_prefix(prefix)?;
        let mut keys = Vec::new();
        collect_files_recursive(&self.root, &self.root, "", prefix, cancel, &mut keys)?;
        keys.sort();
        Ok(keys)
    }

    fn open_byte_source(
        &self,
        key: &str,
        cancel: &CancelToken,
    ) -> Result<Option<Arc<dyn ByteSource>>, IoError> {
        if cancel.is_cancelled() {
            return Err(IoError::Cancelled);
        }
        let path = self.resolve_key(key)?;
        match LocalFileSource::open(&path) {
            Ok(src) => Ok(Some(Arc::new(src))),
            Err(StorageError::Io(err)) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(map_storage_err_to_io(err)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestTempDir;

    #[test]
    fn local_object_store_reads_ranges_lists_prefixes_and_blocks_traversal() {
        let dir = TestTempDir::new("local-object-store");
        let nested = dir.path().join("measurements").join("r10m");
        std::fs::create_dir_all(&nested).expect("mkdir");
        std::fs::write(dir.path().join("zarr.json"), b"{\"zarr_format\":3}").expect("write root");
        std::fs::write(nested.join("b04.bin"), b"0123456789abcdef").expect("write b04");
        std::fs::write(nested.join("b08.bin"), b"fedcba9876543210").expect("write b08");

        let store = LocalObjectStore::open(dir.path()).expect("open store");
        assert!(!store.is_remote());
        let cancel = CancelToken::new();

        // Full get + size cap + missing key.
        assert_eq!(
            store.get("zarr.json", 64, &cancel).expect("get zarr.json"),
            Some(b"{\"zarr_format\":3}".to_vec())
        );
        assert!(matches!(
            store.get("zarr.json", 4, &cancel),
            Err(IoError::InvalidInput(_))
        ));
        assert_eq!(
            store.get("does/not/exist", 64, &cancel).expect("missing"),
            None
        );

        // Range read + past-EOF read.
        assert_eq!(
            store
                .get_range("measurements/r10m/b04.bin", 4, 6, &cancel)
                .expect("range"),
            Some(b"456789".to_vec())
        );
        assert_eq!(
            store
                .get_range("measurements/r10m/b04.bin", 100, 4, &cancel)
                .expect("past eof"),
            Some(Vec::new())
        );

        // ByteSource open.
        let bs = store
            .open_byte_source("measurements/r10m/b08.bin", &cancel)
            .expect("open byte source")
            .expect("present");
        assert_eq!(bs.len(), 16);
        let mut buf = [0u8; 4];
        bs.read_exact_at(2, &mut buf, &cancel).expect("read_at");
        assert_eq!(&buf, b"dcba");

        // Prefix listing.
        assert_eq!(
            store.list_prefix("", &cancel).expect("list all"),
            vec![
                "measurements/r10m/b04.bin".to_owned(),
                "measurements/r10m/b08.bin".to_owned(),
                "zarr.json".to_owned(),
            ]
        );
        assert_eq!(
            store
                .list_prefix("measurements/r10m/", &cancel)
                .expect("list nested"),
            vec![
                "measurements/r10m/b04.bin".to_owned(),
                "measurements/r10m/b08.bin".to_owned(),
            ]
        );

        // Traversal rejection + cancellation.
        assert!(matches!(
            store.get("../escape.txt", 64, &cancel),
            Err(IoError::InvalidInput(_))
        ));
        let cancelled = CancelToken::new();
        cancelled.cancel();
        assert!(
            store
                .get("zarr.json", 64, &cancelled)
                .is_err_and(|e| e.is_cancelled())
        );

        // Opening a regular file as a directory store fails cleanly.
        assert!(matches!(
            LocalObjectStore::open(dir.path().join("zarr.json")),
            Err(StorageError::InvalidPath(_))
        ));
    }

    #[test]
    fn local_object_store_rejects_symlinks_on_direct_reads() {
        let store_dir = TestTempDir::new("local-object-store-symlink-root");
        let outside_dir = TestTempDir::new("local-object-store-symlink-outside");
        let secret_file = outside_dir.path().join("secret.txt");
        std::fs::write(&secret_file, b"TOP_SECRET").expect("write secret");

        let file_link = store_dir.path().join("escaped.txt");
        let dir_link = store_dir.path().join("escaped_dir");

        #[cfg(unix)]
        let links_created = std::os::unix::fs::symlink(&secret_file, &file_link).is_ok()
            && std::os::unix::fs::symlink(outside_dir.path(), &dir_link).is_ok();
        #[cfg(windows)]
        let links_created = std::os::windows::fs::symlink_file(&secret_file, &file_link).is_ok()
            && std::os::windows::fs::symlink_dir(outside_dir.path(), &dir_link).is_ok();
        #[cfg(not(any(unix, windows)))]
        let links_created = false;

        if !links_created {
            // Unprivileged Windows environments without Developer Mode cannot
            // create symlinks; Unix CI and privileged Windows always run this.
            return;
        }

        let store = LocalObjectStore::open(store_dir.path()).expect("open store");
        let cancel = CancelToken::new();
        assert!(matches!(
            store.get("escaped.txt", 1024, &cancel),
            Err(IoError::InvalidInput(_))
        ));
        assert!(matches!(
            store.get_range("escaped.txt", 0, 4, &cancel),
            Err(IoError::InvalidInput(_))
        ));
        assert!(matches!(
            store.open_byte_source("escaped.txt", &cancel),
            Err(IoError::InvalidInput(_))
        ));
        assert!(matches!(
            store.get("escaped_dir/secret.txt", 1024, &cancel),
            Err(IoError::InvalidInput(_))
        ));
        assert!(store.list_prefix("", &cancel).expect("list").is_empty());
    }
}
