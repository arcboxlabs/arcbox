//! Lightweight `lstat`-stamped in-memory metadata index for [`SnapshotCatalog`].

use std::collections::HashMap;
use std::path::Path;

use crate::error::{Result, SnapshotError};
use crate::snapshot::SnapshotMeta;

/// File or directory metadata stamp captured via `symlink_metadata` (`lstat`).
///
/// Comparing stamps lets hot-path lookups confirm cache coherence with a single
/// `lstat` while avoiding `read_dir`, file opens, reads, and JSON parsing when
/// on-disk state has not changed.
#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStamp {
    dev: u64,
    ino: u64,
    nlink: u64,
    mtime: i64,
    mtime_nsec: i64,
    ctime: i64,
    ctime_nsec: i64,
    len: u64,
}

#[cfg(not(unix))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStamp {
    len: u64,
    modified: Option<std::time::SystemTime>,
}

impl FileStamp {
    /// Captures the `lstat` stamp of `path`.
    ///
    /// Returns `Ok(None)` when `path` does not exist, or an error when `path`
    /// is a symbolic link or cannot be inspected.
    pub fn probe(path: &Path) -> Result<Option<Self>> {
        let meta = match std::fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(SnapshotError::from(e)),
        };
        if meta.file_type().is_symlink() {
            return Err(SnapshotError::config(format!(
                "refusing symlink in snapshot catalog path: {}",
                path.display()
            )));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Ok(Some(Self {
                dev: meta.dev(),
                ino: meta.ino(),
                nlink: meta.nlink(),
                mtime: meta.mtime(),
                mtime_nsec: meta.mtime_nsec(),
                ctime: meta.ctime(),
                ctime_nsec: meta.ctime_nsec(),
                len: meta.size(),
            }))
        }
        #[cfg(not(unix))]
        {
            Ok(Some(Self {
                len: meta.len(),
                modified: meta.modified().ok(),
            }))
        }
    }
}

/// Cached snapshot metadata paired with the `meta.json` stamp it was parsed from.
#[derive(Debug, Clone)]
pub struct CachedSnapshot {
    pub meta: SnapshotMeta,
    pub meta_stamp: FileStamp,
}

/// Stamp-coherent in-memory metadata index owned by `SnapshotCatalog`.
#[derive(Debug, Default)]
pub struct CatalogIndex {
    /// Cached snapshots keyed by `snapshot_id`.
    pub entries: HashMap<String, CachedSnapshot>,
    /// Last synchronized stamp of `{data_dir}/snapshots`.
    pub root_stamp: Option<FileStamp>,
    /// Last synchronized stamp of each `{data_dir}/snapshots/{vm_id}` directory.
    pub vm_stamps: HashMap<String, FileStamp>,
}
