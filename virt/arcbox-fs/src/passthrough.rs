//! Passthrough filesystem implementation.
//!
//! Maps guest filesystem operations directly to host filesystem.
//! This is the core filesystem backend that provides actual file I/O.

// Allow casts that are necessary for system calls (libc interop)
#![allow(
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::cast_possible_truncation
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
use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt};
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

    /// Gets the full host path for an inode.
    pub(crate) fn inode_path(&self, inode: u64) -> Result<PathBuf> {
        if inode == Self::ROOT_INODE {
            return Ok(self.root.clone());
        }

        let table = self
            .inodes
            .read()
            .map_err(|_| FsError::Cache("failed to acquire inode lock".to_string()))?;

        let data = table
            .entries
            .get(&inode)
            .ok_or(FsError::InvalidHandle(inode))?;
        let rel = data
            .primary_path()
            .ok_or_else(|| FsError::io(std::io::Error::from_raw_os_error(libc::ENOENT)))?;
        Ok(self.root.join(rel))
    }

    /// Returns the host `(st_dev, st_ino)` and file type recorded when `inode` was registered.
    pub(crate) fn inode_identity(&self, inode: u64) -> Option<(InodeKey, FileType)> {
        let table = self
            .inodes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        table.entries.get(&inode).map(|d| (d.key, d.file_type))
    }

    /// Constructs the full host path for a given parent inode and name.
    #[allow(dead_code, clippy::significant_drop_tightening)]
    fn get_path(&self, parent: u64, name: &OsStr) -> Result<PathBuf> {
        // A FUSE name must be a single safe path component. The guest must
        // never escape the shared root via `/`, `..`, `.`, an empty name, or an
        // absolute path — `Path::join` replaces the base on an absolute arg and
        // never lexically resolves `..`, so an unchecked name is a full
        // host-filesystem escape (reachable read/write, incl. via DAX
        // SETUPMAPPING). This is the single choke point for every name-taking
        // opcode (lookup/create/mkdir/mknod/link/symlink/unlink/rmdir/rename).
        let bytes = name.as_encoded_bytes();
        if bytes.is_empty()
            || bytes == b"."
            || bytes == b".."
            || bytes.contains(&b'/')
            || bytes.contains(&0)
        {
            return Err(FsError::InvalidPath(format!(
                "unsafe FUSE name: {}",
                name.display()
            )));
        }
        if parent == Self::ROOT_INODE {
            return Ok(self.root.join(name));
        }

        let table = self
            .inodes
            .read()
            .map_err(|_| FsError::Cache("failed to acquire inode lock".to_string()))?;

        let parent_data = table
            .entries
            .get(&parent)
            .ok_or(FsError::InvalidHandle(parent))?;
        let parent_rel = parent_data
            .primary_path()
            .ok_or_else(|| FsError::io(std::io::Error::from_raw_os_error(libc::ENOENT)))?;
        Ok(self.root.join(parent_rel).join(name))
    }

    /// Gets the relative path from full path.
    fn relative_path(&self, path: &Path) -> PathBuf {
        path.strip_prefix(&self.root)
            .map_or_else(|_| path.to_path_buf(), Path::to_path_buf)
    }

    /// Creates `FuseAttr` from metadata.
    #[allow(dead_code, clippy::cast_possible_truncation)]
    fn metadata_to_attr(ino: u64, metadata: &std::fs::Metadata) -> crate::fuse::FuseAttr {
        crate::fuse::FuseAttr {
            ino,
            size: metadata.len(),
            blocks: metadata.blocks(),
            atime: metadata.atime() as u64,
            mtime: metadata.mtime() as u64,
            ctime: metadata.ctime() as u64,
            atimensec: metadata.atime_nsec() as u32,
            mtimensec: metadata.mtime_nsec() as u32,
            ctimensec: metadata.ctime_nsec() as u32,
            mode: metadata.mode(),
            nlink: metadata.nlink() as u32,
            uid: metadata.uid(),
            gid: metadata.gid(),
            rdev: metadata.rdev() as u32,
            blksize: metadata.blksize() as u32,
            padding: 0,
        }
    }

    /// Invalidates negative cache for a path.
    fn invalidate_negative_cache(&self, path: &Path) {
        if let Some(ref cache) = self.negative_cache {
            tracing::trace!(path = %path.display(), "invalidating negative cache");
            cache.invalidate(path);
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
        Ok(())
    }

    /// Applies a guest's (Linux) open flags to `OpenOptions`.
    ///
    /// With writeback caching the guest kernel owns the page cache: it reads
    /// pages back through write-only handles to complete partial writes, and
    /// computes append offsets itself, writing back whole pages at their
    /// offset. A write-only open becomes read-write and `O_APPEND` is
    /// dropped, as virtiofsd does; a host `O_APPEND` would move each
    /// page write-back to the end of the file.
    #[allow(dead_code)]
    fn apply_flags(&self, opts: &mut OpenOptions, flags: u32) {
        use crate::fuse::open_flags::{O_ACCMODE, O_APPEND, O_RDWR, O_TRUNC, O_WRONLY};
        let writeback = self.writeback_cache.load(Ordering::Relaxed);
        match flags & O_ACCMODE {
            O_WRONLY if !writeback => opts.write(true),
            O_WRONLY | O_RDWR => opts.read(true).write(true),
            _ => opts.read(true),
        };
        if flags & O_APPEND != 0 && !writeback {
            opts.append(true);
        }
        if flags & O_TRUNC != 0 {
            opts.truncate(true);
        }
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
