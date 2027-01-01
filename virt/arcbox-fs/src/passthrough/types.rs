use std::ffi::OsString;
use std::fs::File;
use std::sync::Arc;
use std::time::Duration;

/// File type enumeration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileType {
    Regular,
    Directory,
    Symlink,
    BlockDevice,
    CharDevice,
    Fifo,
    Socket,
    Unknown,
}

impl FileType {
    pub(super) fn from_mode(mode: u32) -> Self {
        let file_type = mode & u32::from(libc::S_IFMT);
        if file_type == u32::from(libc::S_IFREG) {
            Self::Regular
        } else if file_type == u32::from(libc::S_IFDIR) {
            Self::Directory
        } else if file_type == u32::from(libc::S_IFLNK) {
            Self::Symlink
        } else if file_type == u32::from(libc::S_IFBLK) {
            Self::BlockDevice
        } else if file_type == u32::from(libc::S_IFCHR) {
            Self::CharDevice
        } else if file_type == u32::from(libc::S_IFIFO) {
            Self::Fifo
        } else if file_type == u32::from(libc::S_IFSOCK) {
            Self::Socket
        } else {
            Self::Unknown
        }
    }

    /// Converts to dirent type (DT_*).
    #[must_use]
    pub fn to_dirent_type(self) -> u32 {
        match self {
            Self::Regular => libc::DT_REG as u32,
            Self::Directory => libc::DT_DIR as u32,
            Self::Symlink => libc::DT_LNK as u32,
            Self::BlockDevice => libc::DT_BLK as u32,
            Self::CharDevice => libc::DT_CHR as u32,
            Self::Fifo => libc::DT_FIFO as u32,
            Self::Socket => libc::DT_SOCK as u32,
            Self::Unknown => libc::DT_UNKNOWN as u32,
        }
    }
}

/// Handle data for an open file.
#[derive(Debug)]
#[allow(dead_code)]
pub(super) struct HandleData {
    /// Shared open file allowing concurrent lock-free `pread`/`pwrite`.
    pub(super) file: Arc<File>,
    /// Inode this handle refers to.
    pub(super) inode: u64,
    /// Open flags supplied by the guest.
    pub(super) flags: u32,
    /// Whether the host fd was opened with `O_APPEND` (without writeback cache).
    pub(super) host_append: bool,
    /// Whether the handle permits write operations (`O_WRONLY` or `O_RDWR`).
    pub(super) writable: bool,
}

/// Cached directory entry captured via `fstatat(..., AT_SYMLINK_NOFOLLOW)` during `opendir`.
#[derive(Debug, Clone)]
pub struct CachedDirEntry {
    pub name: OsString,
    pub file_type: FileType,
    pub stat_attr: crate::fuse::FuseAttr,
    pub key: super::inode_table::InodeKey,
    pub rel_path: Option<std::path::PathBuf>,
    pub fixed_ino: Option<u64>,
}

/// Handle data for an open directory.
#[derive(Debug)]
pub(super) struct DirHandleData {
    /// Pinned directory descriptor used for `fsyncdir`.
    pub(super) dir_file: Arc<File>,
    /// Cached directory entries with pre-fetched attributes.
    pub(super) entries: Vec<CachedDirEntry>,
}

/// A directory entry.
#[derive(Debug, Clone)]
pub struct DirEntry {
    /// Entry name.
    pub name: OsString,
    /// Inode number.
    pub ino: u64,
    /// File type.
    pub file_type: FileType,
}

/// Configuration for the passthrough filesystem.
#[derive(Debug, Clone)]
pub struct PassthroughConfig {
    /// Enable negative cache for non-existent file lookups.
    pub negative_cache_enabled: bool,
    /// Maximum entries in the negative cache.
    pub negative_cache_max_entries: usize,
    /// Timeout for negative cache entries.
    pub negative_cache_timeout: Duration,
}

impl Default for PassthroughConfig {
    fn default() -> Self {
        Self::new()
    }
}

impl PassthroughConfig {
    /// Creates a new configuration with default values.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            negative_cache_enabled: true,
            negative_cache_max_entries: 10_000,
            negative_cache_timeout: Duration::from_secs(5),
        }
    }
}
