//! Durable atomic file writes (`sync_all()` + synchronous handle close before
//! rename on Windows) for user settings and catalog state.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::StorageError;
use crate::paths::append_path_suffix;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
const MAX_TEMP_CREATE_ATTEMPTS: usize = 16;
/// Maximum persisted settings/state JSON size (`16 MiB`) enforced by
/// [`read_json_or_default_with_backup`] before buffering into RAM.
const MAX_DEFAULT_JSON_BYTES: u64 = 16 * 1024 * 1024;

fn parent_and_file_name(target: &Path) -> Result<(PathBuf, &std::ffi::OsStr), StorageError> {
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let file_name = target
        .file_name()
        .filter(|n| !n.is_empty())
        .ok_or_else(|| StorageError::InvalidPath(target.display().to_string()))?;
    Ok((parent, file_name))
}

fn sibling_temp_path(parent: &Path, file_name: &std::ffi::OsStr) -> PathBuf {
    let pid = std::process::id();
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut name = OsString::from(".");
    name.push(file_name);
    name.push(format!(".tmp.{pid}.{seq}"));
    parent.join(name)
}

#[cfg(unix)]
fn sync_parent_dir(parent: &Path) {
    if let Ok(dir) = File::open(parent) {
        let _ = dir.sync_all();
    }
}

#[cfg(not(unix))]
fn sync_parent_dir(_parent: &Path) {}

#[cfg(windows)]
fn is_transient_windows_rename_error(err: &std::io::Error) -> bool {
    const ERROR_SHARING_VIOLATION: i32 = 32;
    const ERROR_LOCK_VIOLATION: i32 = 33;
    err.kind() == std::io::ErrorKind::PermissionDenied
        || matches!(
            err.raw_os_error(),
            Some(ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION)
        )
}

#[cfg(windows)]
fn rename_replace(tmp: &Path, target: &Path) -> std::io::Result<()> {
    // On Windows, a transient antivirus/indexer scan or concurrent reader can
    // momentarily hold the destination path; retry briefly before failing.
    let mut last_err = None;
    for attempt in 0..5u64 {
        match fs::rename(tmp, target) {
            Ok(()) => return Ok(()),
            Err(err) if is_transient_windows_rename_error(&err) && attempt < 4 => {
                last_err = Some(err);
                std::thread::sleep(std::time::Duration::from_millis(10 * (1 << attempt)));
            }
            Err(err) => return Err(err),
        }
    }
    Err(last_err.unwrap_or_else(|| std::io::Error::other("atomic rename failed")))
}

#[cfg(not(windows))]
fn rename_replace(tmp: &Path, target: &Path) -> std::io::Result<()> {
    fs::rename(tmp, target)
}

/// RAII guard owning both the open temporary [`File`] handle and its path so
/// Windows always closes the handle *before* removing the temp file on error
/// or panic unwind.
struct TempFileGuard {
    parent: PathBuf,
    file: Option<File>,
    tmp_path: Option<PathBuf>,
}

impl TempFileGuard {
    fn create(path: &Path, private: bool) -> Result<Self, StorageError> {
        let (parent, tmp_path, file) = create_unique_temp(path, private)?;
        Ok(Self {
            parent,
            file: Some(file),
            tmp_path: Some(tmp_path),
        })
    }

    fn file_mut(&mut self) -> Result<&mut File, StorageError> {
        self.file
            .as_mut()
            .ok_or_else(|| StorageError::Io(std::io::Error::other("temp file already closed")))
    }

    fn tmp_path(&self) -> Result<&Path, StorageError> {
        self.tmp_path
            .as_deref()
            .ok_or_else(|| StorageError::Io(std::io::Error::other("temp path missing")))
    }

    fn reopen_for_sync(&mut self) -> Result<(), StorageError> {
        let tmp_path = self.tmp_path()?;
        let file = OpenOptions::new().write(true).open(tmp_path)?;
        self.file = Some(file);
        Ok(())
    }

    fn sync_and_commit(mut self, target: &Path) -> Result<(), StorageError> {
        let file = self
            .file
            .take()
            .ok_or_else(|| StorageError::Io(std::io::Error::other("temp file already closed")))?;
        file.sync_all()?;
        // Explicitly close the file handle before rename (Windows requirement).
        drop(file);
        let tmp_path = self
            .tmp_path
            .as_deref()
            .ok_or_else(|| StorageError::Io(std::io::Error::other("temp path missing")))?;
        rename_replace(tmp_path, target)?;
        // Disarm cleanup only after the atomic rename succeeds.
        self.tmp_path = None;
        sync_parent_dir(&self.parent);
        Ok(())
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        // Drop the file handle first so Windows permits removing the temp file.
        drop(self.file.take());
        if let Some(tmp_path) = self.tmp_path.take() {
            let _ = fs::remove_file(tmp_path);
        }
    }
}

/// Atomically and durably write `bytes` to `path`.
///
/// Writes to a unique sibling temporary file in the same directory, flushes
/// data and metadata via `sync_all()`, **closes the `File` handle synchronously
/// before renaming** (required on Windows), atomically renames over `path`,
/// and best-effort fsyncs the parent directory on Unix.
pub fn write_atomic_durable(path: &Path, bytes: &[u8]) -> Result<(), StorageError> {
    write_atomic_impl(path, bytes, false)
}

/// Atomically and durably stream content to `path` via a caller closure `f`
/// writing directly into a unique sibling temporary [`File`].
///
/// Flushes via `sync_all()`, closes the handle synchronously **before**
/// renaming (required on Windows), atomically renames over `path`, and
/// removes the temporary file if `f` returns `Err` (including cancellation) or
/// panics.
pub fn write_file_atomic_durable<T, E, F>(path: &Path, f: F) -> Result<T, E>
where
    E: From<StorageError>,
    F: FnOnce(&mut File) -> Result<T, E>,
{
    write_file_atomic_impl(path, false, f)
}

fn write_file_atomic_impl<T, E, F>(path: &Path, private: bool, f: F) -> Result<T, E>
where
    E: From<StorageError>,
    F: FnOnce(&mut File) -> Result<T, E>,
{
    let mut guard = TempFileGuard::create(path, private)?;
    let value = f(guard.file_mut()?)?;
    guard.sync_and_commit(path)?;
    Ok(value)
}

/// Atomically and durably write a file via a path-based writer closure (such as
/// SQLite opening a sibling temporary database file).
///
/// Closes the initial 0-byte reservation handle before invoking `f(tmp_path)`
/// (required on Windows), re-opens with write access for `sync_all()`, closes
/// the handle before `rename_replace`, and guarantees temp-file cleanup via
/// [`TempFileGuard`] on both error and panic unwind.
pub(crate) fn write_path_atomic_durable<T, E, F, M>(
    path: &Path,
    f: F,
    map_storage_err: M,
) -> Result<T, E>
where
    F: FnOnce(&Path) -> Result<T, E>,
    M: Fn(StorageError) -> E,
{
    let mut guard = TempFileGuard::create(path, false).map_err(&map_storage_err)?;
    // Close the 0-byte reservation handle before the path-based writer opens
    // `tmp_path` (required on Windows; e.g. SQLite treats an empty file as a
    // fresh database).
    drop(guard.file.take());
    let value = f(guard.tmp_path().map_err(&map_storage_err)?)?;
    // Windows `FlushFileBuffers` (`sync_all`) requires write access on the
    // handle; `f` must have closed its own handle before returning.
    guard.reopen_for_sync().map_err(&map_storage_err)?;
    guard.sync_and_commit(path).map_err(&map_storage_err)?;
    Ok(value)
}

fn create_unique_temp(
    path: &Path,
    private: bool,
) -> Result<(PathBuf, PathBuf, File), StorageError> {
    let (parent, file_name) = parent_and_file_name(path)?;
    fs::create_dir_all(&parent)?;
    let mut last_err = None;
    for _ in 0..MAX_TEMP_CREATE_ATTEMPTS {
        let tmp_path = sibling_temp_path(&parent, file_name);
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if private {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        #[cfg(not(unix))]
        let _ = private;
        match opts.open(&tmp_path) {
            Ok(file) => return Ok((parent, tmp_path, file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                // Retry with the next sequence number without touching the
                // pre-existing colliding file.
                last_err = Some(err);
            }
            Err(err) => return Err(StorageError::Io(err)),
        }
    }
    Err(StorageError::Io(last_err.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "failed to allocate unique temporary file",
        )
    })))
}

fn write_atomic_impl(path: &Path, bytes: &[u8], private: bool) -> Result<(), StorageError> {
    write_file_atomic_impl(path, private, |file| {
        file.write_all(bytes).map_err(StorageError::Io)
    })
}

fn write_json_impl<T: Serialize>(
    path: &Path,
    value: &T,
    private: bool,
) -> Result<(), StorageError> {
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    write_atomic_impl(path, &bytes, private)
}

#[cfg(unix)]
fn mix_os_urandom(hasher: &mut blake3::Hasher) -> bool {
    use std::io::Read;
    let Ok(mut urandom) = File::open("/dev/urandom") else {
        return false;
    };
    let mut raw = [0u8; 32];
    if urandom.read_exact(&mut raw).is_ok() {
        hasher.update(&raw);
        true
    } else {
        false
    }
}

#[cfg(not(unix))]
fn mix_os_urandom(_hasher: &mut blake3::Hasher) -> bool {
    false
}

/// Generate a fresh 256-bit (64 lowercase hex characters) ephemeral session
/// token using OS-seeded entropy mixed through BLAKE3, with zero `unsafe` code.
///
/// On Unix, draws 32 bytes directly from `/dev/urandom` (falling back to
/// fresh-thread `RandomState` mixing if unavailable). On Windows and fallback
/// paths, spawns 3 short-lived threads whose per-thread `RandomState::new()`
/// keys are independently seeded from the OS CSPRNG, mixed with `SystemTime`,
/// `Instant`, and process ID via `blake3::Hasher`.
pub fn generate_ephemeral_token() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::BuildHasher;
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    let mut hasher = blake3::Hasher::new();
    hasher.update(b"veldmap-ephemeral-token-v1");
    hasher.update(&std::process::id().to_le_bytes());
    hasher.update(&TMP_SEQ.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    if let Ok(dur) = SystemTime::now().duration_since(UNIX_EPOCH) {
        hasher.update(&dur.as_nanos().to_le_bytes());
    }
    let now = Instant::now();
    hasher.update(&now.elapsed().as_nanos().to_le_bytes());

    if !mix_os_urandom(&mut hasher) {
        // Each newly spawned thread initializes an independent 128-bit OS
        // CSPRNG seed for `RandomState`, isolated from the caller's thread-local
        // `HashMap` state; 3 threads provide >256 bits of independent entropy.
        for lane in 0u64..3 {
            let handle = std::thread::spawn(move || {
                let state = RandomState::new();
                let mut out = [0u8; 32];
                for (i, chunk) in out.as_chunks_mut::<8>().0.iter_mut().enumerate() {
                    let h = state.hash_one((lane, i as u64, 0x9E37_79B9_7F4A_7C15u64));
                    *chunk = h.to_le_bytes();
                }
                out
            });
            if let Ok(bytes) = handle.join() {
                hasher.update(&bytes);
            } else {
                let state = RandomState::new();
                hasher.update(&state.hash_one(lane).to_le_bytes());
            }
        }
    }

    hasher.finalize().to_hex().to_string()
}

/// Serialize `value` as pretty JSON and persist it via atomic durable write
/// with standard user permissions (suitable for sanitized user-exported project
/// files such as `.veldmap.json`).
pub fn write_json_durable<T: Serialize>(path: &Path, value: &T) -> Result<(), StorageError> {
    write_json_impl(path, value, false)
}

/// Serialize `value` as pretty JSON and persist it via private atomic durable
/// write (`0600` permissions on Unix).
pub fn write_json_durable_private<T: Serialize>(
    path: &Path,
    value: &T,
) -> Result<(), StorageError> {
    write_json_impl(path, value, true)
}

/// Outcome of loading a schema-versioned persisted JSON configuration file.
#[derive(Debug)]
pub struct VersionedJsonLoad<T> {
    pub value: T,
    /// Set when the on-disk file declared a schema `version > max_supported`.
    /// Callers must NOT rename the file to `.corrupt` and must inhibit writes
    /// to that file during the session so newer-version data is preserved.
    pub unsupported_future_version: Option<u32>,
}

fn check_max_schema_version(bytes: &[u8], max_supported: u32) -> Result<(), StorageError> {
    #[derive(serde::Deserialize)]
    struct VersionProbe {
        version: Option<serde_json::Value>,
    }
    if let Ok(probe) = serde_json::from_slice::<VersionProbe>(bytes)
        && let Some(found) = probe.version.as_ref().and_then(serde_json::Value::as_u64)
        && found > u64::from(max_supported)
    {
        return Err(StorageError::UnsupportedSchemaVersion {
            found: u32::try_from(found).unwrap_or(u32::MAX),
            max_supported,
        });
    }
    Ok(())
}

/// Read and deserialize a bounded regular UTF-8 JSON file without renaming it
/// on parse failure (suitable for explicitly opened user project files).
pub fn read_json_limited<T: DeserializeOwned>(
    path: &Path,
    max_bytes: u64,
) -> Result<T, StorageError> {
    let bytes = crate::file_source::read_regular_file_bytes_limited(path, max_bytes)?;
    Ok(serde_json::from_slice(&bytes)?)
}

/// Read and deserialize a schema-versioned bounded JSON file, returning
/// [`StorageError::UnsupportedSchemaVersion`] if the top-level `"version"`
/// exceeds `max_supported_version`.
pub fn read_versioned_json_limited<T: DeserializeOwned>(
    path: &Path,
    max_bytes: u64,
    max_supported_version: u32,
) -> Result<T, StorageError> {
    let bytes = crate::file_source::read_regular_file_bytes_limited(path, max_bytes)?;
    check_max_schema_version(&bytes, max_supported_version)?;
    Ok(serde_json::from_slice(&bytes)?)
}

/// Read a schema-versioned JSON config file from `path`, falling back to
/// `T::default()` when missing, unreadable, or unsupported.
///
/// - Corrupt/malformed JSON (including `"version": 0` or missing `"version"`)
///   is backed up to `<path>.corrupt` via atomic rename.
/// - Files written by a newer schema (`version > max_supported_version`) are
///   left untouched on disk (no `.corrupt` rename) and reported via
///   [`VersionedJsonLoad::unsupported_future_version`] so the caller can
///   inhibit writes for that file during the session.
pub fn read_versioned_json_or_default_with_backup<T: DeserializeOwned + Default>(
    path: &Path,
    max_supported_version: u32,
) -> VersionedJsonLoad<T> {
    match read_versioned_json_limited::<T>(path, MAX_DEFAULT_JSON_BYTES, max_supported_version) {
        Ok(value) => VersionedJsonLoad {
            value,
            unsupported_future_version: None,
        },
        Err(StorageError::UnsupportedSchemaVersion {
            found,
            max_supported,
        }) => {
            tracing::warn!(
                path = %path.display(),
                found_version = found,
                max_supported_version = max_supported,
                "Persisted JSON uses a newer schema version; preserving file on disk and running with defaults"
            );
            VersionedJsonLoad {
                value: T::default(),
                unsupported_future_version: Some(found),
            }
        }
        Err(StorageError::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => {
            VersionedJsonLoad {
                value: T::default(),
                unsupported_future_version: None,
            }
        }
        Err(StorageError::Json(err)) => {
            let backup = append_path_suffix(path, ".corrupt");
            match rename_replace(path, &backup) {
                Ok(()) => {
                    tracing::warn!(
                        path = %path.display(),
                        backup = %backup.display(),
                        error = %err,
                        "Failed to parse persisted JSON; backed up corrupt file and using defaults"
                    );
                }
                Err(rename_err) => {
                    tracing::warn!(
                        path = %path.display(),
                        backup = %backup.display(),
                        parse_error = %err,
                        backup_error = %rename_err,
                        "Failed to parse persisted JSON and failed to back up corrupt file; using defaults"
                    );
                }
            }
            VersionedJsonLoad {
                value: T::default(),
                unsupported_future_version: None,
            }
        }
        Err(err) => {
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "Failed to read persisted JSON; using defaults"
            );
            VersionedJsonLoad {
                value: T::default(),
                unsupported_future_version: None,
            }
        }
    }
}

/// Read JSON from `path`, falling back to `T::default()` when missing or
/// unreadable. On JSON parse failure, preserves the corrupt file as
/// `<path>.corrupt` via atomic rename so a subsequent save never silently
/// destroys a hand-edited configuration file.
pub fn read_json_or_default_with_backup<T: DeserializeOwned + Default>(path: &Path) -> T {
    read_versioned_json_or_default_with_backup(path, u32::MAX).value
}

#[cfg(test)]
#[path = "atomic_tests.rs"]
mod tests;
