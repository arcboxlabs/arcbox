//! Passthrough filesystem implementation.
//!
//! Maps guest filesystem operations directly to host filesystem.
//! This is the core filesystem backend that provides actual file I/O.

// Allow casts and cross-platform mode_t/dev_t widening necessary for libc interop
#![allow(
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::cast_possible_truncation,
    clippy::unnecessary_cast,
    clippy::useless_conversion
)]

mod directories;
mod fd_ops;
mod file_handles;
mod inode_ops;
mod inode_table;
mod metadata;
mod node_ops;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_hardening;
mod types;

use crate::cache::{NegativeCache, NegativeCacheConfig};
use crate::error::{FsError, Result};
use fd_ops::{
    fstat_fd, fstatat_nofollow, stat_file_type, stat_key, stat_to_attr, validate_component,
};
pub(crate) use inode_table::InodeKey;
use inode_table::InodeTable;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

pub use types::{DirEntry, FileType, PassthroughConfig};
use types::{DirHandleData, HandleData};

/// Passthrough filesystem.
///
/// Implements a passthrough filesystem that maps all operations
/// to the underlying host filesystem. Includes negative caching
/// to optimize lookups for non-existent files.
pub struct PassthroughFs {
    /// Root directory path on host.
    root: PathBuf,
    /// Anchored host file descriptor for the share root directory.
    root_dir: File,
    /// Synchronized inode table and `O(1)` reverse indexes.
    inodes: RwLock<InodeTable>,
    /// Next inode number.
    next_inode: AtomicU64,
    /// File handle to data mapping.
    handles: RwLock<HashMap<u64, HandleData>>,
    /// Directory handle to data mapping.
    dir_handles: RwLock<HashMap<u64, DirHandleData>>,
    /// Next handle number.
    next_handle: AtomicU64,
    /// Negative cache for non-existent paths.
    negative_cache: Option<NegativeCache>,
    /// Whether the session negotiated `FUSE_WRITEBACK_CACHE`.
    writeback_cache: AtomicBool,
    /// Configuration.
    #[allow(dead_code)]
    config: PassthroughConfig,
}

impl PassthroughFs {
    /// Root inode number.
    pub const ROOT_INODE: u64 = 1;

    /// Creates a new passthrough filesystem with default configuration.
    ///
    /// # Errors
    ///
    /// Returns [`FsError::InvalidPath`] if the root path is not a directory.
    pub fn new(root: impl Into<PathBuf>) -> Result<Self> {
        Self::with_config(root, PassthroughConfig::default())
    }

    /// Creates a new passthrough filesystem with custom configuration.
    ///
    /// # Errors
    ///
    /// Returns [`FsError::InvalidPath`] if the root path is not a directory.
    pub fn with_config(root: impl Into<PathBuf>, config: PassthroughConfig) -> Result<Self> {
        let root = root.into();
        let root_cstr = std::ffi::CString::new(root.as_os_str().as_bytes()).map_err(|_| {
            FsError::InvalidPath(format!("root path contains NUL: {}", root.display()))
        })?;
        // SAFETY: `root_cstr` is NUL-terminated; `O_DIRECTORY | O_CLOEXEC` guarantees we only open a directory.
        let raw_root_fd = unsafe {
            libc::open(
                root_cstr.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if raw_root_fd < 0 {
            return Err(FsError::InvalidPath(format!(
                "root path is not a directory: {}",
                root.display()
            )));
        }
        // SAFETY: `raw_root_fd` is a valid, freshly opened descriptor owned solely by `root_dir`.
        let root_dir = unsafe { File::from_raw_fd(raw_root_fd) };
        let root_stat = fstat_fd(root_dir.as_raw_fd()).map_err(|e| {
            FsError::io(std::io::Error::new(
                e.kind(),
                format!("failed to stat root path '{}': {e}", root.display()),
            ))
        })?;
        if stat_file_type(&root_stat) != FileType::Directory {
            return Err(FsError::InvalidPath(format!(
                "root path is not a directory: {}",
                root.display()
            )));
        }
        let root_key = stat_key(&root_stat);
        let negative_cache = if config.negative_cache_enabled {
            Some(NegativeCache::new(NegativeCacheConfig {
                max_entries: config.negative_cache_max_entries,
                timeout: config.negative_cache_timeout,
                adaptive_ttl: Some(crate::cache::AdaptiveTtlConfig::default()),
            }))
        } else {
            None
        };

        Ok(Self {
            root,
            root_dir,
            inodes: RwLock::new(InodeTable::with_root(Self::ROOT_INODE, root_key)),
            next_inode: AtomicU64::new(Self::ROOT_INODE + 1),
            handles: RwLock::new(HashMap::new()),
            dir_handles: RwLock::new(HashMap::new()),
            next_handle: AtomicU64::new(1),
            negative_cache,
            writeback_cache: AtomicBool::new(false),
            config,
        })
    }

    /// Returns the root directory path.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns a reference to the negative cache, if enabled.
    #[must_use]
    pub fn negative_cache(&self) -> Option<&NegativeCache> {
        self.negative_cache.as_ref()
    }

    /// Allocates a new inode number.
    fn alloc_inode(&self) -> u64 {
        self.next_inode.fetch_add(1, Ordering::Relaxed)
    }

    /// Allocates a new handle number.
    fn alloc_handle(&self) -> u64 {
        self.next_handle.fetch_add(1, Ordering::Relaxed)
    }

    /// Returns the host `(st_dev, st_ino)` and file type recorded when `inode` was registered.
    pub(crate) fn inode_identity(&self, inode: u64) -> Option<(InodeKey, FileType)> {
        let table = self
            .inodes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        table.entries.get(&inode).map(|d| (d.key, d.file_type))
    }

    /// Invalidates negative cache for a path.
    fn invalidate_negative_cache(&self, path: &Path) {
        if let Some(ref cache) = self.negative_cache {
            tracing::trace!(path = %path.display(), "invalidating negative cache");
            cache.invalidate(path);
        }
    }

    /// Invalidates negative cache for `prefix` and any cached descendants.
    fn invalidate_negative_cache_prefix(&self, prefix: &Path) {
        if let Some(ref cache) = self.negative_cache {
            tracing::trace!(prefix = %prefix.display(), "invalidating negative cache prefix");
            cache.invalidate_prefix(prefix);
        }
    }

    /// Records whether the FUSE session negotiated `FUSE_WRITEBACK_CACHE`,
    /// which changes how guest open flags map onto host files.
    pub fn set_writeback_cache(&self, enabled: bool) {
        self.writeback_cache.store(enabled, Ordering::Relaxed);
    }

    /// Drops what a FUSE session left behind when it ends (`FUSE_DESTROY`,
    /// or a device reset when the guest reboots): every open file and
    /// directory handle, and every inode but the root, as virtiofsd does.
    /// The next session starts from the root and cannot name any of them,
    /// so they would otherwise stay open for the life of the server. Inode
    /// and handle numbers keep counting up, so a stale one is not found
    /// instead of naming something else.
    ///
    /// # Errors
    ///
    /// Returns [`FsError::Cache`] if a table's lock is poisoned.
    pub fn end_session(&self) -> Result<()> {
        fn poisoned<T>(_: T) -> FsError {
            FsError::Cache("failed to acquire session lock".to_string())
        }
        self.handles.write().map_err(poisoned)?.clear();
        self.dir_handles.write().map_err(poisoned)?.clear();
        self.inodes
            .write()
            .map_err(poisoned)?
            .retain_only_root(Self::ROOT_INODE);
        if let Some(ref cache) = self.negative_cache {
            cache.clear();
        }
        Ok(())
    }

    fn register_inode_key(
        &self,
        rel_path: PathBuf,
        file_type: FileType,
        key: InodeKey,
    ) -> Result<u64> {
        let mut table = self
            .inodes
            .write()
            .map_err(|_| FsError::Cache("failed to acquire inode lock".to_string()))?;
        Ok(table.register_or_inc(|| self.alloc_inode(), rel_path, file_type, key))
    }

    pub(super) fn host_open_flags(&self, flags: u32, creating: bool) -> libc::c_int {
        use crate::fuse::open_flags::{O_ACCMODE, O_APPEND, O_EXCL, O_RDWR, O_TRUNC, O_WRONLY};
        let writeback = self.writeback_cache.load(Ordering::Relaxed);
        let mut out = match flags & O_ACCMODE {
            O_WRONLY if !writeback => libc::O_WRONLY,
            O_WRONLY | O_RDWR => libc::O_RDWR,
            _ => libc::O_RDONLY,
        };
        if (flags & O_APPEND) != 0 && !writeback {
            out |= libc::O_APPEND;
        }
        if (flags & O_TRUNC) != 0 {
            out |= libc::O_TRUNC;
        }
        if creating {
            out |= libc::O_CREAT;
            if (flags & O_EXCL) != 0 {
                out |= libc::O_EXCL;
            }
        }
        out | libc::O_NOFOLLOW | libc::O_CLOEXEC
    }

    fn make_handle_data(&self, file: File, inode: u64, flags: u32) -> HandleData {
        use crate::fuse::open_flags::{O_ACCMODE, O_APPEND, O_RDWR, O_WRONLY};
        let writeback = self.writeback_cache.load(Ordering::Relaxed);
        let writable = matches!(flags & O_ACCMODE, O_WRONLY | O_RDWR);
        let host_append = (flags & O_APPEND) != 0 && !writeback;
        HandleData {
            file: Arc::new(file),
            inode,
            flags,
            host_append,
            writable,
        }
    }
}

// Internal counters and atomics (next_inode, next_handle, negative_cache, config)
// are intentionally omitted from Debug — they are implementation details that
// add noise without aiding diagnostics.
#[allow(clippy::missing_fields_in_debug)]
impl std::fmt::Debug for PassthroughFs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PassthroughFs")
            .field("root", &self.root)
            .field("inodes", &self.inodes.read().map_or(0, |i| i.len()))
            .field("handles", &self.handles.read().map_or(0, |h| h.len()))
            .field(
                "dir_handles",
                &self.dir_handles.read().map_or(0, |h| h.len()),
            )
            .finish()
    }
}
