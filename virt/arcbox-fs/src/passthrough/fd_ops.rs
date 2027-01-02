use std::ffi::{CStr, CString, OsStr};
use std::fs::File;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use crate::error::{FsError, Result};
use crate::fuse::FuseAttr;

use super::PassthroughFs;
use super::inode_table::InodeKey;
use super::types::FileType;

/// A directory descriptor anchored to `PassthroughFs::root_dir` or an owned child fd.
pub(super) enum DirFd<'a> {
    Root(BorrowedFd<'a>),
    Owned(OwnedFd),
}

impl DirFd<'_> {
    pub(super) fn as_raw_fd(&self) -> RawFd {
        match self {
            Self::Root(fd) => fd.as_raw_fd(),
            Self::Owned(fd) => fd.as_raw_fd(),
        }
    }
}

/// Validates a single FUSE path component, rejecting empty names, `.`, `..`, `/`, and NUL.
pub(super) fn validate_component(name: &OsStr) -> Result<CString> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes == b"." || bytes == b".." || bytes.contains(&b'/') {
        return Err(FsError::InvalidPath(format!(
            "unsafe FUSE name: {}",
            name.display()
        )));
    }
    CString::new(bytes).map_err(|_| {
        FsError::InvalidPath(format!(
            "FUSE name contains interior NUL: {}",
            name.display()
        ))
    })
}

pub(super) fn fstat_fd(fd: RawFd) -> std::io::Result<libc::stat> {
    // SAFETY: `libc::stat` is an all-integer C struct valid when zero-initialized.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is an open descriptor and `st` points to writable `libc::stat` storage.
    if unsafe { libc::fstat(fd, &raw mut st) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(st)
}

pub(super) fn fstatat_nofollow(dir_fd: RawFd, name: &CStr) -> std::io::Result<libc::stat> {
    // SAFETY: `libc::stat` is an all-integer C struct valid when zero-initialized.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `dir_fd` is a live directory fd, `name` is NUL-terminated, and `AT_SYMLINK_NOFOLLOW` prevents symlink traversal.
    if unsafe {
        libc::fstatat(
            dir_fd,
            name.as_ptr(),
            &raw mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error());
    }
    Ok(st)
}

#[allow(clippy::unnecessary_cast)]
pub(super) const fn stat_key(st: &libc::stat) -> InodeKey {
    InodeKey {
        dev: st.st_dev as u64,
        ino: st.st_ino as u64,
    }
}

pub(super) fn stat_file_type(st: &libc::stat) -> FileType {
    FileType::from_mode(u32::from(st.st_mode))
}

#[allow(clippy::unnecessary_cast)]
pub(super) fn stat_to_attr(ino: u64, st: &libc::stat) -> FuseAttr {
    FuseAttr {
        ino,
        size: st.st_size as u64,
        blocks: st.st_blocks as u64,
        atime: st.st_atime as u64,
        mtime: st.st_mtime as u64,
        ctime: st.st_ctime as u64,
        atimensec: st.st_atime_nsec as u32,
        mtimensec: st.st_mtime_nsec as u32,
        ctimensec: st.st_ctime_nsec as u32,
        mode: u32::from(st.st_mode),
        nlink: st.st_nlink as u32,
        uid: st.st_uid,
        gid: st.st_gid,
        rdev: st.st_rdev as u32,
        blksize: st.st_blksize as u32,
        padding: 0,
    }
}

impl PassthroughFs {
    /// Walks `rel_dir` from `self.root_dir` one component at a time using
    /// `openat(..., O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)` so no
    /// intermediate symlink can ever be traversed.
    pub(super) fn open_rel_dir(&self, rel_dir: &Path) -> Result<DirFd<'_>> {
        if rel_dir.as_os_str().is_empty() {
            return Ok(DirFd::Root(self.root_dir.as_fd()));
        }

        let mut cur: Option<OwnedFd> = None;
        for comp in rel_dir.components() {
            let Component::Normal(part) = comp else {
                return Err(FsError::InvalidPath(format!(
                    "non-normal relative directory component in '{}'",
                    rel_dir.display()
                )));
            };
            let cstr = validate_component(part)?;
            let base_fd = cur
                .as_ref()
                .map_or_else(|| self.root_dir.as_raw_fd(), AsRawFd::as_raw_fd);
            // SAFETY: `base_fd` is a valid open directory fd and `cstr` is NUL-terminated.
            let raw = unsafe {
                libc::openat(
                    base_fd,
                    cstr.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if raw < 0 {
                return Err(FsError::io(std::io::Error::last_os_error()));
            }
            // SAFETY: `raw` is a freshly opened descriptor owned solely by `OwnedFd`.
            cur = Some(unsafe { OwnedFd::from_raw_fd(raw) });
        }

        cur.map(DirFd::Owned).ok_or_else(|| {
            FsError::InvalidPath("empty relative directory component walk".to_string())
        })
    }

    /// Opens a tracked directory inode without following symlinks and verifies
    /// its `(st_dev, st_ino)` matches registration.
    pub(super) fn open_dir_inode(&self, dir_inode: u64) -> Result<(DirFd<'_>, PathBuf)> {
        if dir_inode == Self::ROOT_INODE {
            return Ok((DirFd::Root(self.root_dir.as_fd()), PathBuf::new()));
        }

        let (candidates, expected_key, file_type) = {
            let table = self
                .inodes
                .read()
                .map_err(|_| FsError::Cache("failed to acquire inode lock".to_string()))?;
            let data = table
                .entries
                .get(&dir_inode)
                .ok_or(FsError::InvalidHandle(dir_inode))?;
            (data.paths.clone(), data.key, data.file_type)
        };

        if file_type != FileType::Directory {
            return Err(FsError::io(std::io::Error::from_raw_os_error(
                libc::ENOTDIR,
            )));
        }

        let mut last_err = None;
        for rel in candidates {
            match self.open_rel_dir(&rel) {
                Ok(dir_fd) => {
                    let st = fstat_fd(dir_fd.as_raw_fd()).map_err(FsError::io)?;
                    if stat_file_type(&st) == FileType::Directory && stat_key(&st) == expected_key {
                        return Ok((dir_fd, rel));
                    }
                    last_err = Some(FsError::io(std::io::Error::from_raw_os_error(libc::ESTALE)));
                }
                Err(e) => last_err = Some(e),
            }
        }

        Err(last_err
            .unwrap_or_else(|| FsError::io(std::io::Error::from_raw_os_error(libc::ENOENT))))
    }

    /// Resolves a non-root inode to `(parent_dir_fd, leaf_cstr, expected_key, expected_type)`.
    pub(super) fn resolve_parent_and_leaf(
        &self,
        inode: u64,
    ) -> Result<(DirFd<'_>, CString, InodeKey, FileType)> {
        if inode == Self::ROOT_INODE {
            return Err(FsError::InvalidPath(
                "root inode has no parent component".to_string(),
            ));
        }

        let (candidates, expected_key, file_type) = {
            let table = self
                .inodes
                .read()
                .map_err(|_| FsError::Cache("failed to acquire inode lock".to_string()))?;
            let data = table
                .entries
                .get(&inode)
                .ok_or(FsError::InvalidHandle(inode))?;
            (data.paths.clone(), data.key, data.file_type)
        };

        let mut last_err = None;
        for rel in &candidates {
            let Some(leaf) = rel.file_name() else {
                continue;
            };
            let leaf_cstr = validate_component(leaf)?;
            let parent_rel = rel.parent().unwrap_or_else(|| Path::new(""));
            match self.open_rel_dir(parent_rel) {
                Ok(dir_fd) => {
                    if candidates.len() > 1 {
                        if let Ok(st) = fstatat_nofollow(dir_fd.as_raw_fd(), &leaf_cstr)
                            && stat_key(&st) == expected_key
                        {
                            return Ok((dir_fd, leaf_cstr, expected_key, file_type));
                        }
                        last_err =
                            Some(FsError::io(std::io::Error::from_raw_os_error(libc::ENOENT)));
                        continue;
                    }
                    return Ok((dir_fd, leaf_cstr, expected_key, file_type));
                }
                Err(e) => last_err = Some(e),
            }
        }

        Err(last_err
            .unwrap_or_else(|| FsError::io(std::io::Error::from_raw_os_error(libc::ENOENT))))
    }

    /// Finds an open `Arc<File>` handle referencing `inode` (for unlinked-but-open fds).
    pub(super) fn find_open_handle_file(&self, inode: u64) -> Option<Arc<File>> {
        self.find_handle_file(inode, None, false)
    }

    /// Finds an open `Arc<File>` handle for `inode`, preferring `preferred_fh` when provided
    /// and filtering to writable handles when `require_writable` is set.
    pub(super) fn find_handle_file(
        &self,
        inode: u64,
        preferred_fh: Option<u64>,
        require_writable: bool,
    ) -> Option<Arc<File>> {
        let handles = self.handles.read().ok()?;
        if let Some(fh) = preferred_fh
            && let Some(h) = handles.get(&fh)
            && h.inode == inode
            && (!require_writable || h.writable)
        {
            return Some(Arc::clone(&h.file));
        }
        handles
            .values()
            .find(|h| h.inode == inode && (!require_writable || h.writable))
            .map(|h| Arc::clone(&h.file))
    }
}
