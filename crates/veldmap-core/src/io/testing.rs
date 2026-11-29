//! In-memory and read-amplification-instrumented [`ByteSource`] test doubles.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::sync::{CancelToken, lock_unpoisoned};

use super::byte_source::{ByteSource, IoError};
use super::object_store::{ObjectStore, validate_object_key, validate_object_prefix};

/// In-memory [`ByteSource`] backed by a shared byte slice.
#[derive(Clone, Debug)]
pub struct MemoryByteSource {
    bytes: Arc<[u8]>,
    remote: bool,
}

impl MemoryByteSource {
    /// Wrap an owned `Vec<u8>` as a [`MemoryByteSource`].
    pub fn from_vec(bytes: Vec<u8>) -> Self {
        Self {
            bytes: Arc::from(bytes),
            remote: false,
        }
    }

    /// Wrap a shared slice as a [`MemoryByteSource`].
    pub fn new(bytes: Arc<[u8]>) -> Self {
        Self {
            bytes,
            remote: false,
        }
    }

    /// Mark whether this test source reports [`ByteSource::is_remote`].
    pub const fn with_remote(mut self, remote: bool) -> Self {
        self.remote = remote;
        self
    }
}

impl ByteSource for MemoryByteSource {
    fn len(&self) -> u64 {
        self.bytes.len() as u64
    }

    fn is_remote(&self) -> bool {
        self.remote
    }

    fn read_at(&self, offset: u64, buf: &mut [u8], cancel: &CancelToken) -> Result<usize, IoError> {
        if cancel.is_cancelled() {
            return Err(IoError::Cancelled);
        }
        if buf.is_empty() || offset >= self.bytes.len() as u64 {
            return Ok(0);
        }
        let start = offset as usize;
        let avail = self.bytes.len() - start;
        let count = avail.min(buf.len());
        buf[..count].copy_from_slice(&self.bytes[start..start + count]);
        Ok(count)
    }
}

/// Recorded positioned read span captured by [`CountingByteSource`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ByteReadSpan {
    pub offset: u64,
    pub len: usize,
}

/// Snapshot of I/O activity observed by [`CountingByteSource`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReadStats {
    pub read_calls: u64,
    pub bytes_read: u64,
    pub spans: Vec<ByteReadSpan>,
}

/// Instrumentation wrapper around any [`ByteSource`] recording read calls,
/// byte counts, and exact `(offset, len)` spans for read-amplification tests.
pub struct CountingByteSource {
    inner: Arc<dyn ByteSource>,
    read_calls: AtomicU64,
    bytes_read: AtomicU64,
    spans: std::sync::Mutex<Vec<ByteReadSpan>>,
}

impl CountingByteSource {
    /// Wrap `inner` with positioned read accounting.
    pub fn new(inner: Arc<dyn ByteSource>) -> Self {
        Self {
            inner,
            read_calls: AtomicU64::new(0),
            bytes_read: AtomicU64::new(0),
            spans: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// Total `read_at` calls issued so far.
    pub fn read_calls(&self) -> u64 {
        self.read_calls.load(Ordering::Acquire)
    }

    /// Total bytes returned by `read_at` calls so far.
    pub fn bytes_read(&self) -> u64 {
        self.bytes_read.load(Ordering::Acquire)
    }

    /// Snapshot read counts and exact `(offset, len)` spans.
    pub fn snapshot(&self) -> ReadStats {
        let spans = lock_unpoisoned(&self.spans).clone();
        ReadStats {
            read_calls: self.read_calls(),
            bytes_read: self.bytes_read(),
            spans,
        }
    }

    /// Clear recorded counters and spans.
    pub fn reset(&self) {
        self.read_calls.store(0, Ordering::Release);
        self.bytes_read.store(0, Ordering::Release);
        lock_unpoisoned(&self.spans).clear();
    }
}

impl ByteSource for CountingByteSource {
    fn len(&self) -> u64 {
        self.inner.len()
    }

    fn is_remote(&self) -> bool {
        self.inner.is_remote()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8], cancel: &CancelToken) -> Result<usize, IoError> {
        let n = self.inner.read_at(offset, buf, cancel)?;
        self.read_calls.fetch_add(1, Ordering::AcqRel);
        self.bytes_read.fetch_add(n as u64, Ordering::AcqRel);
        if n > 0 {
            lock_unpoisoned(&self.spans).push(ByteReadSpan { offset, len: n });
        }
        Ok(n)
    }
}

/// In-memory [`ObjectStore`] test double backed by a sorted `BTreeMap`.
#[derive(Clone, Debug, Default)]
pub struct MemoryObjectStore {
    objects: BTreeMap<String, Arc<[u8]>>,
    remote: bool,
}

impl MemoryObjectStore {
    /// Create an empty in-memory object store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert an object under relative `key`.
    pub fn insert(&mut self, key: impl Into<String>, bytes: impl Into<Vec<u8>>) {
        self.objects.insert(key.into(), Arc::from(bytes.into()));
    }

    /// Mark whether this test store reports [`ObjectStore::is_remote`].
    pub const fn with_remote(mut self, remote: bool) -> Self {
        self.remote = remote;
        self
    }
}

impl ObjectStore for MemoryObjectStore {
    fn is_remote(&self) -> bool {
        self.remote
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
        let key = validate_object_key(key)?;
        let Some(data) = self.objects.get(key) else {
            return Ok(None);
        };
        if data.len() > max_bytes {
            return Err(IoError::InvalidInput(format!(
                "object '{key}' ({} B) exceeds limit {max_bytes} B",
                data.len()
            )));
        }
        Ok(Some(data.to_vec()))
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
        let key = validate_object_key(key)?;
        let Some(data) = self.objects.get(key) else {
            return Ok(None);
        };
        if len == 0 || offset >= data.len() as u64 {
            return Ok(Some(Vec::new()));
        }
        let start = offset as usize;
        let end = start.saturating_add(len).min(data.len());
        Ok(Some(data[start..end].to_vec()))
    }

    fn list_prefix(&self, prefix: &str, cancel: &CancelToken) -> Result<Vec<String>, IoError> {
        if cancel.is_cancelled() {
            return Err(IoError::Cancelled);
        }
        let prefix = validate_object_prefix(prefix)?;
        Ok(self
            .objects
            .keys()
            .filter(|k| k.starts_with(prefix))
            .cloned()
            .collect())
    }

    fn open_byte_source(
        &self,
        key: &str,
        cancel: &CancelToken,
    ) -> Result<Option<Arc<dyn ByteSource>>, IoError> {
        if cancel.is_cancelled() {
            return Err(IoError::Cancelled);
        }
        let key = validate_object_key(key)?;
        let Some(data) = self.objects.get(key) else {
            return Ok(None);
        };
        Ok(Some(Arc::new(
            MemoryByteSource::new(Arc::clone(data)).with_remote(self.remote),
        )))
    }
}
