use super::*;

fn join_rel(parent_rel: &Path, name: &OsStr) -> PathBuf {
    if parent_rel.as_os_str().is_empty() {
        PathBuf::from(name)
    } else {
        parent_rel.join(name)
    }
}

impl PassthroughFs {
    fn register_created(
        &self,
        parent_rel: &Path,
        name: &OsStr,
        file_type: FileType,
        st: &libc::stat,
    ) -> Result<(u64, crate::fuse::FuseAttr)> {
        let rel_path = join_rel(parent_rel, name);
        self.invalidate_negative_cache(&self.root.join(&rel_path));
        let inode = self.register_inode_key(rel_path, file_type, stat_key(st))?;
        Ok((inode, stat_to_attr(inode, st)))
    }

    /// Creates a regular file via directory-FD anchored `openat(..., O_CREAT | O_NOFOLLOW)`.
    pub fn create(
        &self,
        parent: u64,
        name: &OsStr,
        mode: u32,
        flags: u32,
    ) -> Result<(u64, crate::fuse::FuseAttr, u64)> {
        let name_cstr = validate_component(name)?;
        let (parent_fd, parent_rel) = self.open_dir_inode(parent)?;
        let host_flags = self.host_open_flags(flags, true);

        // SAFETY: `parent_fd` is a live directory fd, `name_cstr` is NUL-terminated, and `O_NOFOLLOW` rejects pre-existing symlinks.
        let raw_fd = unsafe {
            libc::openat(
                parent_fd.as_raw_fd(),
                name_cstr.as_ptr(),
                host_flags,
                libc::c_uint::from((mode & 0o7777) as u16),
            )
        };
        if raw_fd < 0 {
            return Err(FsError::io(std::io::Error::last_os_error()));
        }
        // SAFETY: `raw_fd` is a freshly opened descriptor owned solely by `file`.
        let file = unsafe { File::from_raw_fd(raw_fd) };
        let st = fstat_fd(file.as_raw_fd()).map_err(FsError::io)?;
        if stat_file_type(&st) != FileType::Regular {
            return Err(FsError::io(std::io::Error::from_raw_os_error(libc::EIO)));
        }

        let (inode, attr) = self.register_created(&parent_rel, name, FileType::Regular, &st)?;
        let handle = self.alloc_handle();
        let handle_data = self.make_handle_data(file, inode, flags);
        self.handles
            .write()
            .map_err(|_| FsError::Cache("failed to acquire handle lock".to_string()))?
            .insert(handle, handle_data);
        Ok((inode, attr, handle))
    }

    /// Creates a directory via `mkdirat` + `fchmod` on the opened `O_NOFOLLOW` directory fd.
    pub fn mkdir(
        &self,
        parent: u64,
        name: &OsStr,
        mode: u32,
    ) -> Result<(u64, crate::fuse::FuseAttr)> {
        let name_cstr = validate_component(name)?;
        let (parent_fd, parent_rel) = self.open_dir_inode(parent)?;
        let perm = (mode & 0o7777) as libc::mode_t;

        // SAFETY: `parent_fd` is a live directory fd and `name_cstr` is NUL-terminated.
        if unsafe { libc::mkdirat(parent_fd.as_raw_fd(), name_cstr.as_ptr(), perm) } != 0 {
            return Err(FsError::io(std::io::Error::last_os_error()));
        }
        // SAFETY: `O_DIRECTORY | O_NOFOLLOW` opens only the newly created directory without following symlinks.
        let raw_dir = unsafe {
            libc::openat(
                parent_fd.as_raw_fd(),
                name_cstr.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if raw_dir < 0 {
            return Err(FsError::io(std::io::Error::last_os_error()));
        }
        // SAFETY: `raw_dir` is a freshly opened descriptor owned solely by `dir_fd`.
        let dir_fd = unsafe { OwnedFd::from_raw_fd(raw_dir) };
        // SAFETY: `dir_fd` is a valid open directory descriptor.
        if unsafe { libc::fchmod(dir_fd.as_raw_fd(), perm) } != 0 {
            return Err(FsError::io(std::io::Error::last_os_error()));
        }
        let st = fstat_fd(dir_fd.as_raw_fd()).map_err(FsError::io)?;
        self.register_created(&parent_rel, name, FileType::Directory, &st)
    }

    /// Creates a symbolic link via `symlinkat`.
    pub fn symlink(
        &self,
        parent: u64,
        name: &OsStr,
        target: &Path,
    ) -> Result<(u64, crate::fuse::FuseAttr)> {
        let name_cstr = validate_component(name)?;
        let target_cstr = std::ffi::CString::new(target.as_os_str().as_bytes())
            .map_err(|_| FsError::InvalidPath("symlink target contains NUL".to_string()))?;
        let (parent_fd, parent_rel) = self.open_dir_inode(parent)?;

        // SAFETY: `parent_fd` is a live directory fd and both CStrings are NUL-terminated.
        if unsafe {
            libc::symlinkat(
                target_cstr.as_ptr(),
                parent_fd.as_raw_fd(),
                name_cstr.as_ptr(),
            )
        } != 0
        {
            return Err(FsError::io(std::io::Error::last_os_error()));
        }
        let st = fstatat_nofollow(parent_fd.as_raw_fd(), &name_cstr).map_err(FsError::io)?;
        self.register_created(&parent_rel, name, FileType::Symlink, &st)
    }

    /// Creates a hard link via `linkat` without following symlinks (`flags = 0`).
    pub fn link(
        &self,
        inode: u64,
        new_parent: u64,
        new_name: &OsStr,
    ) -> Result<(u64, crate::fuse::FuseAttr)> {
        if inode == Self::ROOT_INODE {
            return Err(FsError::io(std::io::Error::from_raw_os_error(libc::EPERM)));
        }
        let new_name_cstr = validate_component(new_name)?;
        let (old_parent_fd, old_name_cstr, expected_key, expected_type) =
            self.resolve_parent_and_leaf(inode)?;
        if expected_type == FileType::Directory {
            return Err(FsError::io(std::io::Error::from_raw_os_error(libc::EPERM)));
        }
        let before =
            fstatat_nofollow(old_parent_fd.as_raw_fd(), &old_name_cstr).map_err(FsError::io)?;
        if stat_key(&before) != expected_key {
            return Err(FsError::io(std::io::Error::from_raw_os_error(libc::ESTALE)));
        }

        let (new_parent_fd, new_parent_rel) = self.open_dir_inode(new_parent)?;
        // SAFETY: both directory fds are live, names are NUL-terminated, and flags=0 does not follow symlinks.
        if unsafe {
            libc::linkat(
                old_parent_fd.as_raw_fd(),
                old_name_cstr.as_ptr(),
                new_parent_fd.as_raw_fd(),
                new_name_cstr.as_ptr(),
                0,
            )
        } != 0
        {
            return Err(FsError::io(std::io::Error::last_os_error()));
        }

        let st =
            fstatat_nofollow(new_parent_fd.as_raw_fd(), &new_name_cstr).map_err(FsError::io)?;
        let new_rel = join_rel(&new_parent_rel, new_name);
        self.invalidate_negative_cache(&self.root.join(&new_rel));
        self.inodes
            .write()
            .map_err(|_| FsError::Cache("failed to acquire inode lock".to_string()))?
            .add_link_alias(inode, new_rel);
        Ok((inode, stat_to_attr(inode, &st)))
    }

    /// Creates a special file node via `mkfifoat` / `mknodat`.
    #[allow(clippy::cast_possible_truncation)]
    pub fn mknod(
        &self,
        parent: u64,
        name: &OsStr,
        mode: u32,
        rdev: u64,
    ) -> Result<(u64, crate::fuse::FuseAttr)> {
        let name_cstr = validate_component(name)?;
        let (parent_fd, parent_rel) = self.open_dir_inode(parent)?;
        let kind = mode & u32::from(libc::S_IFMT);

        let ret = if kind == u32::from(libc::S_IFIFO) {
            // SAFETY: `parent_fd` is a live directory fd and `name_cstr` is NUL-terminated.
            unsafe {
                libc::mkfifoat(
                    parent_fd.as_raw_fd(),
                    name_cstr.as_ptr(),
                    (mode & 0o7777) as libc::mode_t,
                )
            }
        } else {
            // SAFETY: `parent_fd` is a live directory fd and `name_cstr` is NUL-terminated.
            unsafe {
                libc::mknodat(
                    parent_fd.as_raw_fd(),
                    name_cstr.as_ptr(),
                    mode as libc::mode_t,
                    rdev as libc::dev_t,
                )
            }
        };
        if ret != 0 {
            return Err(FsError::io(std::io::Error::last_os_error()));
        }
        let st = fstatat_nofollow(parent_fd.as_raw_fd(), &name_cstr).map_err(FsError::io)?;
        self.register_created(&parent_rel, name, stat_file_type(&st), &st)
    }

    fn unlink_entry(&self, parent: u64, name: &OsStr, flags: libc::c_int) -> Result<()> {
        let name_cstr = validate_component(name)?;
        let (parent_fd, parent_rel) = self.open_dir_inode(parent)?;
        // SAFETY: `parent_fd` is a live directory fd and `unlinkat` never follows leaf symlinks.
        if unsafe { libc::unlinkat(parent_fd.as_raw_fd(), name_cstr.as_ptr(), flags) } != 0 {
            return Err(FsError::io(std::io::Error::last_os_error()));
        }
        let rel = join_rel(&parent_rel, name);
        if let Ok(mut table) = self.inodes.write() {
            table.detach_path(&rel);
        }
        Ok(())
    }

    /// Removes a non-directory entry via `unlinkat(..., 0)`.
    pub fn unlink(&self, parent: u64, name: &OsStr) -> Result<()> {
        self.unlink_entry(parent, name, 0)
    }

    /// Removes an empty directory via `unlinkat(..., AT_REMOVEDIR)`.
    pub fn rmdir(&self, parent: u64, name: &OsStr) -> Result<()> {
        self.unlink_entry(parent, name, libc::AT_REMOVEDIR)
    }

    /// Renames a file or directory via `renameat` / `renameatx_np` / `renameat2`,
    /// cascading updated paths across all cached descendants.
    pub fn rename(
        &self,
        parent: u64,
        name: &OsStr,
        new_parent: u64,
        new_name: &OsStr,
        flags: u32,
    ) -> Result<()> {
        use crate::fuse::rename_flags::{RENAME_EXCHANGE, RENAME_NOREPLACE};

        if (flags & !(RENAME_NOREPLACE | RENAME_EXCHANGE)) != 0
            || (flags & (RENAME_NOREPLACE | RENAME_EXCHANGE))
                == (RENAME_NOREPLACE | RENAME_EXCHANGE)
        {
            return Err(FsError::io(std::io::Error::from_raw_os_error(libc::EINVAL)));
        }

        let old_cstr = validate_component(name)?;
        let new_cstr = validate_component(new_name)?;
        let (old_fd, old_parent_rel) = self.open_dir_inode(parent)?;
        let (new_fd, new_parent_rel) = self.open_dir_inode(new_parent)?;

        let exchange = (flags & RENAME_EXCHANGE) != 0;
        let same_hardlink = !exchange
            && match (
                fstatat_nofollow(old_fd.as_raw_fd(), &old_cstr),
                fstatat_nofollow(new_fd.as_raw_fd(), &new_cstr),
            ) {
                (Ok(old_st), Ok(new_st)) => stat_key(&old_st) == stat_key(&new_st),
                _ => false,
            };

        let ret = if flags == 0 {
            // SAFETY: both directory fds are live and names are NUL-terminated.
            unsafe {
                libc::renameat(
                    old_fd.as_raw_fd(),
                    old_cstr.as_ptr(),
                    new_fd.as_raw_fd(),
                    new_cstr.as_ptr(),
                )
            }
        } else {
            #[cfg(target_os = "macos")]
            {
                let df = if (flags & RENAME_NOREPLACE) != 0 {
                    libc::RENAME_EXCL
                } else {
                    libc::RENAME_SWAP
                };
                // SAFETY: both directory fds are live and names are NUL-terminated.
                unsafe {
                    libc::renameatx_np(
                        old_fd.as_raw_fd(),
                        old_cstr.as_ptr(),
                        new_fd.as_raw_fd(),
                        new_cstr.as_ptr(),
                        df,
                    )
                }
            }
            #[cfg(target_os = "linux")]
            {
                // SAFETY: both directory fds are live, names are NUL-terminated, and `SYS_renameat2` works on both glibc and musl.
                let rc = unsafe {
                    libc::syscall(
                        libc::SYS_renameat2,
                        old_fd.as_raw_fd(),
                        old_cstr.as_ptr(),
                        new_fd.as_raw_fd(),
                        new_cstr.as_ptr(),
                        libc::c_uint::from(flags),
                    )
                };
                if rc == 0 { 0 } else { -1 }
            }
        };
        if ret != 0 {
            return Err(FsError::io(std::io::Error::last_os_error()));
        }

        let old_rel = join_rel(&old_parent_rel, name);
        let new_rel = join_rel(&new_parent_rel, new_name);
        self.invalidate_negative_cache_prefix(&self.root.join(&old_rel));
        self.invalidate_negative_cache_prefix(&self.root.join(&new_rel));
        if !same_hardlink {
            self.inodes
                .write()
                .map_err(|_| FsError::Cache("failed to acquire inode lock".to_string()))?
                .cascade_rename(&old_rel, &new_rel, exchange);
        }
        Ok(())
    }
}
