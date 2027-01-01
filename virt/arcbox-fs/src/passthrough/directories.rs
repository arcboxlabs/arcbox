use std::ffi::CStr;

use super::types::CachedDirEntry;
use super::*;

struct DirStream(*mut libc::DIR);

impl Drop for DirStream {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a non-null `DIR*` returned by `fdopendir` and owned solely by `DirStream`.
        unsafe {
            libc::closedir(self.0);
        }
    }
}

fn dup_cloexec(fd: std::os::fd::RawFd) -> Result<std::os::fd::RawFd> {
    // SAFETY: `fd` is a live file descriptor; `F_DUPFD_CLOEXEC` duplicates it atomically with `FD_CLOEXEC`.
    let dup = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if dup < 0 {
        Err(FsError::io(std::io::Error::last_os_error()))
    } else {
        Ok(dup)
    }
}

fn clear_errno() {
    #[cfg(target_os = "macos")]
    // SAFETY: `__error()` returns the current thread's errno pointer on Darwin.
    unsafe {
        *libc::__error() = 0;
    }
    #[cfg(not(target_os = "macos"))]
    // SAFETY: `__errno_location()` returns the current thread's errno pointer on Linux.
    unsafe {
        *libc::__errno_location() = 0;
    }
}

impl PassthroughFs {
    /// Opens a directory via `O_NOFOLLOW | O_DIRECTORY` and snapshots its entries
    /// with a single `fstatat(..., AT_SYMLINK_NOFOLLOW)` per entry.
    pub fn opendir(&self, inode: u64) -> Result<u64> {
        let (dir_fd, dir_rel) = self.open_dir_inode(inode)?;
        let raw_dir = dir_fd.as_raw_fd();
        let dot_st = fstat_fd(raw_dir).map_err(FsError::io)?;

        let sync_raw = dup_cloexec(raw_dir)?;
        // SAFETY: `sync_raw` is a freshly duplicated descriptor owned solely by `dir_file`.
        let dir_file = Arc::new(unsafe { File::from_raw_fd(sync_raw) });

        let iter_raw = dup_cloexec(raw_dir)?;
        // SAFETY: `iter_raw` is a valid directory descriptor; on success `fdopendir` takes ownership of it.
        let dirp = unsafe { libc::fdopendir(iter_raw) };
        if dirp.is_null() {
            let err = std::io::Error::last_os_error();
            // SAFETY: `fdopendir` failed, so `iter_raw` is still owned by us and must be closed.
            unsafe {
                libc::close(iter_raw);
            }
            return Err(FsError::io(err));
        }
        let stream = DirStream(dirp);

        let mut entries = Vec::new();
        entries.push(CachedDirEntry {
            name: OsString::from("."),
            file_type: FileType::Directory,
            stat_attr: stat_to_attr(inode, &dot_st),
            key: stat_key(&dot_st),
            rel_path: None,
            fixed_ino: Some(inode),
        });

        let (dotdot_ino, dotdot_st) = if inode == Self::ROOT_INODE {
            (Self::ROOT_INODE, dot_st)
        } else {
            let parent_rel = dir_rel.parent().unwrap_or_else(|| Path::new(""));
            let p_ino = self
                .inodes
                .read()
                .ok()
                .and_then(|t| t.path_index.get(parent_rel).copied())
                .unwrap_or(Self::ROOT_INODE);
            let p_fd = self.open_rel_dir(parent_rel)?;
            let p_st = fstat_fd(p_fd.as_raw_fd()).map_err(FsError::io)?;
            (p_ino, p_st)
        };
        entries.push(CachedDirEntry {
            name: OsString::from(".."),
            file_type: FileType::Directory,
            stat_attr: stat_to_attr(dotdot_ino, &dotdot_st),
            key: stat_key(&dotdot_st),
            rel_path: None,
            fixed_ino: Some(dotdot_ino),
        });

        loop {
            clear_errno();
            // SAFETY: `stream.0` is an open `DIR*` exclusively accessed in this function.
            let dent = unsafe { libc::readdir(stream.0) };
            if dent.is_null() {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error().unwrap_or(0) != 0 {
                    return Err(FsError::io(err));
                }
                break;
            }

            // SAFETY: `(*dent).d_name` is a NUL-terminated filename inside the live `dirent`.
            let name_cstr = unsafe { CStr::from_ptr((*dent).d_name.as_ptr()) };
            let bytes = name_cstr.to_bytes();
            if bytes == b"." || bytes == b".." {
                continue;
            }

            let st = match fstatat_nofollow(raw_dir, name_cstr) {
                Ok(st) => st,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(FsError::io(e)),
            };

            let name = OsStr::from_bytes(bytes).to_os_string();
            let rel_path = if dir_rel.as_os_str().is_empty() {
                PathBuf::from(&name)
            } else {
                dir_rel.join(&name)
            };

            entries.push(CachedDirEntry {
                name,
                file_type: stat_file_type(&st),
                stat_attr: stat_to_attr(0, &st),
                key: stat_key(&st),
                rel_path: Some(rel_path),
                fixed_ino: None,
            });
        }

        let handle = self.alloc_handle();
        self.dir_handles
            .write()
            .map_err(|_| FsError::Cache("failed to acquire dir handle lock".to_string()))?
            .insert(handle, DirHandleData { dir_file, entries });

        Ok(handle)
    }

    /// Reads directory entries starting at `offset` (`FUSE_READDIR`, no lookup refcount bump).
    pub fn readdir(&self, handle: u64, offset: u64) -> Result<Vec<DirEntry>> {
        let cached = self.readdir_cached(handle, offset)?;
        let table = self
            .inodes
            .read()
            .map_err(|_| FsError::Cache("failed to acquire inode lock".to_string()))?;

        Ok(cached
            .into_iter()
            .map(|item| {
                let ino = item
                    .fixed_ino
                    .or_else(|| table.key_index.get(&item.key).copied())
                    .unwrap_or(item.key.ino);
                DirEntry {
                    name: item.name,
                    ino,
                    file_type: item.file_type,
                }
            })
            .collect())
    }

    /// Returns pre-statted directory entries from `offset` for `FUSE_READDIRPLUS`.
    pub(crate) fn readdir_cached(&self, handle: u64, offset: u64) -> Result<Vec<CachedDirEntry>> {
        let dir_handles = self
            .dir_handles
            .read()
            .map_err(|_| FsError::Cache("failed to acquire dir handle lock".to_string()))?;
        let data = dir_handles
            .get(&handle)
            .ok_or(FsError::InvalidHandle(handle))?;
        Ok(data.entries.iter().skip(offset as usize).cloned().collect())
    }

    /// Registers or increments lookup refcount for a single `READDIRPLUS` entry
    /// using its pre-fetched `fstatat` attributes without a second `lstat`.
    pub(crate) fn materialize_readdirplus_entry(
        &self,
        item: &CachedDirEntry,
    ) -> Result<(u64, crate::fuse::FuseAttr)> {
        if let Some(fixed) = item.fixed_ino {
            let mut attr = item.stat_attr;
            attr.ino = fixed;
            return Ok((fixed, attr));
        }

        let Some(ref rel_path) = item.rel_path else {
            return Err(FsError::InvalidPath(
                "missing relative path on child dirent".to_string(),
            ));
        };

        let ino = {
            let table = self
                .inodes
                .read()
                .map_err(|_| FsError::Cache("failed to acquire inode lock".to_string()))?;
            if let Some(&existing) = table.key_index.get(&item.key)
                && let Some(data) = table.entries.get(&existing)
                && data.paths.contains(rel_path)
            {
                data.inc_ref();
                Some(existing)
            } else {
                None
            }
        };

        let resolved_ino = match ino {
            Some(existing) => existing,
            None => self.register_inode_key(rel_path.clone(), item.file_type, item.key)?,
        };
        let mut attr = item.stat_attr;
        attr.ino = resolved_ino;
        Ok((resolved_ino, attr))
    }

    /// Releases (closes) a directory handle.
    pub fn releasedir(&self, handle: u64) -> Result<()> {
        self.dir_handles
            .write()
            .map_err(|_| FsError::Cache("failed to acquire dir handle lock".to_string()))?
            .remove(&handle);
        Ok(())
    }

    /// Syncs an open directory handle via its pinned directory descriptor.
    pub fn fsyncdir(&self, handle: u64, _datasync: bool) -> Result<()> {
        let dir_file = {
            let dir_handles = self
                .dir_handles
                .read()
                .map_err(|_| FsError::Cache("failed to acquire dir handle lock".to_string()))?;
            let data = dir_handles
                .get(&handle)
                .ok_or(FsError::InvalidHandle(handle))?;
            Arc::clone(&data.dir_file)
        };
        dir_file.sync_all().map_err(FsError::io)
    }
}
