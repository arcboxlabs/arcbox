use super::*;

fn apply_fd_attrs(
    fd: std::os::fd::RawFd,
    mode: Option<u32>,
    uid: Option<u32>,
    gid: Option<u32>,
    size: Option<u64>,
    times: Option<&[libc::timespec; 2]>,
) -> Result<()> {
    if let Some(m) = mode {
        // SAFETY: `fd` is a valid open descriptor verified against the tracked inode.
        if unsafe { libc::fchmod(fd, (m & 0o7777) as libc::mode_t) } != 0 {
            return Err(FsError::io(std::io::Error::last_os_error()));
        }
    }
    if uid.is_some() || gid.is_some() {
        let u = uid.unwrap_or(-1_i32 as libc::uid_t);
        let g = gid.unwrap_or(-1_i32 as libc::gid_t);
        // SAFETY: `fd` is a valid open descriptor verified against the tracked inode.
        if unsafe { libc::fchown(fd, u, g) } != 0 {
            return Err(FsError::io(std::io::Error::last_os_error()));
        }
    }
    if let Some(len) = size {
        let off = libc::off_t::try_from(len)
            .map_err(|_| FsError::io(std::io::Error::from_raw_os_error(libc::EFBIG)))?;
        // SAFETY: `fd` is a valid writable regular-file descriptor verified against the tracked inode.
        if unsafe { libc::ftruncate(fd, off) } != 0 {
            return Err(FsError::io(std::io::Error::last_os_error()));
        }
    }
    if let Some(ts) = times {
        // SAFETY: `fd` is a valid open descriptor and `ts` points to two initialized `timespec` structs.
        if unsafe { libc::futimens(fd, ts.as_ptr()) } != 0 {
            return Err(FsError::io(std::io::Error::last_os_error()));
        }
    }
    Ok(())
}

fn to_timespec(opt: Option<(i64, u32)>) -> libc::timespec {
    opt.map_or(
        libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_OMIT,
        },
        |(sec, nsec)| {
            if nsec == libc::UTIME_NOW as u32 {
                libc::timespec {
                    tv_sec: 0,
                    tv_nsec: libc::UTIME_NOW,
                }
            } else {
                libc::timespec {
                    tv_sec: sec,
                    tv_nsec: libc::c_long::from(nsec),
                }
            }
        },
    )
}

impl PassthroughFs {
    /// Looks up a name in a directory using directory-FD anchored `fstatat(..., AT_SYMLINK_NOFOLLOW)`.
    pub fn lookup(&self, parent: u64, name: &OsStr) -> Result<(u64, crate::fuse::FuseAttr)> {
        let name_cstr = validate_component(name)?;
        let (parent_fd, parent_rel) = self.open_dir_inode(parent)?;
        let rel_path = if parent_rel.as_os_str().is_empty() {
            PathBuf::from(name)
        } else {
            parent_rel.join(name)
        };
        let cache_key = self.root.join(&rel_path);

        if let Some(ref cache) = self.negative_cache
            && cache.contains(&cache_key)
        {
            return Err(FsError::not_found(cache_key.display().to_string()));
        }

        let st = match fstatat_nofollow(parent_fd.as_raw_fd(), &name_cstr) {
            Ok(st) => st,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if let Some(ref cache) = self.negative_cache {
                    cache.insert(cache_key.clone());
                }
                return Err(FsError::not_found(cache_key.display().to_string()));
            }
            Err(e) => return Err(FsError::io(e)),
        };

        let key = stat_key(&st);
        let file_type = stat_file_type(&st);

        {
            let table = self
                .inodes
                .read()
                .map_err(|_| FsError::Cache("failed to acquire inode lock".to_string()))?;
            if let Some(&ino) = table.key_index.get(&key)
                && let Some(data) = table.entries.get(&ino)
                && data.paths.contains(&rel_path)
            {
                data.inc_ref();
                return Ok((ino, stat_to_attr(ino, &st)));
            }
        }

        let inode = self.register_inode_key(rel_path, file_type, key)?;
        Ok((inode, stat_to_attr(inode, &st)))
    }

    /// Decrements the reference count of an inode atomically.
    pub fn forget(&self, inode: u64, nlookup: u64) {
        if inode == Self::ROOT_INODE || nlookup == 0 {
            return;
        }

        let reached_zero = {
            let Ok(table) = self.inodes.read() else {
                return;
            };
            let Some(data) = table.entries.get(&inode) else {
                return;
            };
            let prev = data
                .refcount
                .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                    Some(current.saturating_sub(nlookup))
                })
                .unwrap_or(0);
            prev <= nlookup
        };

        if reached_zero && let Ok(mut table) = self.inodes.write() {
            table.remove_if_unreferenced(Self::ROOT_INODE, inode);
        }
    }

    /// Gets file attributes without following symlinks.
    pub fn getattr(&self, inode: u64) -> Result<crate::fuse::FuseAttr> {
        if inode == Self::ROOT_INODE {
            let st = fstat_fd(self.root_dir.as_raw_fd()).map_err(FsError::io)?;
            return Ok(stat_to_attr(inode, &st));
        }

        match self.resolve_parent_and_leaf(inode) {
            Ok((parent_fd, leaf_cstr, expected_key, _)) => {
                match fstatat_nofollow(parent_fd.as_raw_fd(), &leaf_cstr) {
                    Ok(st) if stat_key(&st) == expected_key => return Ok(stat_to_attr(inode, &st)),
                    Ok(_) => {
                        return Err(FsError::io(std::io::Error::from_raw_os_error(libc::ESTALE)));
                    }
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                        return Err(FsError::io(e));
                    }
                    Err(_) => {}
                }
            }
            Err(e) => {
                if let Some(open_file) = self.find_open_handle_file(inode) {
                    let st = fstat_fd(open_file.as_raw_fd()).map_err(FsError::io)?;
                    return Ok(stat_to_attr(inode, &st));
                }
                return Err(e);
            }
        }
        if let Some(open_file) = self.find_open_handle_file(inode) {
            let st = fstat_fd(open_file.as_raw_fd()).map_err(FsError::io)?;
            return Ok(stat_to_attr(inode, &st));
        }
        Err(FsError::io(std::io::Error::from_raw_os_error(libc::ENOENT)))
    }

    /// Sets file attributes using open-FD and `AT_SYMLINK_NOFOLLOW` operations.
    #[allow(clippy::too_many_arguments)]
    pub fn setattr(
        &self,
        inode: u64,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<(i64, u32)>,
        mtime: Option<(i64, u32)>,
    ) -> Result<crate::fuse::FuseAttr> {
        self.setattr_with_handle(inode, None, mode, uid, gid, size, atime, mtime)
    }

    /// Sets file attributes, optionally using an open `FATTR_FH` file handle for truncation
    /// or unlinked-inode updates.
    #[allow(clippy::too_many_arguments)]
    pub fn setattr_with_handle(
        &self,
        inode: u64,
        fh: Option<u64>,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<(i64, u32)>,
        mtime: Option<(i64, u32)>,
    ) -> Result<crate::fuse::FuseAttr> {
        let times =
            (atime.is_some() || mtime.is_some()).then(|| [to_timespec(atime), to_timespec(mtime)]);

        if inode == Self::ROOT_INODE {
            if size.is_some() {
                return Err(FsError::io(std::io::Error::from_raw_os_error(libc::EISDIR)));
            }
            apply_fd_attrs(
                self.root_dir.as_raw_fd(),
                mode,
                uid,
                gid,
                None,
                times.as_ref(),
            )?;
            return self.getattr(inode);
        }

        let fallback_unlinked = |err: FsError| -> Result<crate::fuse::FuseAttr> {
            if let Some(new_len) = size {
                let Some(wfile) = self.find_handle_file(inode, fh, true) else {
                    return Err(err);
                };
                apply_fd_attrs(wfile.as_raw_fd(), None, None, None, Some(new_len), None)?;
            }
            if mode.is_some() || uid.is_some() || gid.is_some() || times.is_some() {
                let Some(any_file) = self.find_handle_file(inode, fh, false) else {
                    return Err(err);
                };
                apply_fd_attrs(any_file.as_raw_fd(), mode, uid, gid, None, times.as_ref())?;
            }
            self.getattr(inode)
        };

        let (parent_fd, leaf_cstr, expected_key, expected_type) =
            match self.resolve_parent_and_leaf(inode) {
                Ok(v) => v,
                Err(e) => return fallback_unlinked(e),
            };

        match fstatat_nofollow(parent_fd.as_raw_fd(), &leaf_cstr) {
            Ok(st) if stat_key(&st) != expected_key => {
                return Err(FsError::io(std::io::Error::from_raw_os_error(libc::ESTALE)));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return fallback_unlinked(FsError::io(e));
            }
            Err(e) => return Err(FsError::io(e)),
        }

        if let Some(new_len) = size {
            if expected_type == FileType::Directory {
                return Err(FsError::io(std::io::Error::from_raw_os_error(libc::EISDIR)));
            }
            if expected_type != FileType::Regular {
                return Err(FsError::io(std::io::Error::from_raw_os_error(libc::EINVAL)));
            }
            if let Some(fh_id) = fh
                && let Some(wfile) = self.find_handle_file(inode, Some(fh_id), true)
            {
                apply_fd_attrs(wfile.as_raw_fd(), None, None, None, Some(new_len), None)?;
            } else {
                // SAFETY: `parent_fd` is a live directory fd and `O_NOFOLLOW` blocks symlink traversal.
                let raw_wfd = unsafe {
                    libc::openat(
                        parent_fd.as_raw_fd(),
                        leaf_cstr.as_ptr(),
                        libc::O_WRONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    )
                };
                if raw_wfd >= 0 {
                    // SAFETY: `raw_wfd` is a freshly opened descriptor owned solely by `OwnedFd`.
                    let wfd = unsafe { OwnedFd::from_raw_fd(raw_wfd) };
                    let wst = fstat_fd(wfd.as_raw_fd()).map_err(FsError::io)?;
                    if stat_key(&wst) != expected_key || stat_file_type(&wst) != FileType::Regular {
                        return Err(FsError::io(std::io::Error::from_raw_os_error(libc::ESTALE)));
                    }
                    apply_fd_attrs(wfd.as_raw_fd(), None, None, None, Some(new_len), None)?;
                } else {
                    let open_err = std::io::Error::last_os_error();
                    if let Some(wfile) = self.find_handle_file(inode, fh, true) {
                        apply_fd_attrs(wfile.as_raw_fd(), None, None, None, Some(new_len), None)?;
                    } else {
                        return Err(FsError::io(open_err));
                    }
                }
            }
        }

        if mode.is_some() || uid.is_some() || gid.is_some() || times.is_some() {
            #[cfg(target_os = "macos")]
            let flags = libc::O_RDONLY | libc::O_SYMLINK | libc::O_NONBLOCK | libc::O_CLOEXEC;
            #[cfg(not(target_os = "macos"))]
            let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;

            // SAFETY: `parent_fd` is a live directory fd; `O_SYMLINK`/`O_NOFOLLOW` prevents following leaf symlinks.
            let raw_fd = unsafe { libc::openat(parent_fd.as_raw_fd(), leaf_cstr.as_ptr(), flags) };
            if raw_fd >= 0 {
                // SAFETY: `raw_fd` is a freshly opened descriptor owned solely by `OwnedFd`.
                let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
                let fst = fstat_fd(fd.as_raw_fd()).map_err(FsError::io)?;
                if stat_key(&fst) != expected_key {
                    return Err(FsError::io(std::io::Error::from_raw_os_error(libc::ESTALE)));
                }
                apply_fd_attrs(fd.as_raw_fd(), mode, uid, gid, None, times.as_ref())?;
            } else {
                if let Some(m) = mode {
                    #[cfg(target_os = "macos")]
                    // SAFETY: `AT_SYMLINK_NOFOLLOW` modifies the node itself without following symlinks.
                    if unsafe {
                        libc::fchmodat(
                            parent_fd.as_raw_fd(),
                            leaf_cstr.as_ptr(),
                            (m & 0o7777) as libc::mode_t,
                            libc::AT_SYMLINK_NOFOLLOW,
                        )
                    } != 0
                    {
                        return Err(FsError::io(std::io::Error::last_os_error()));
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        if expected_type == FileType::Symlink {
                            return Err(FsError::io(std::io::Error::from_raw_os_error(
                                libc::EOPNOTSUPP,
                            )));
                        }
                        // SAFETY: `parent_fd` is live and `O_PATH | O_NOFOLLOW` pins the non-symlink inode even when mode is 0o000.
                        let raw_pfd = unsafe {
                            libc::openat(
                                parent_fd.as_raw_fd(),
                                leaf_cstr.as_ptr(),
                                libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                            )
                        };
                        if raw_pfd < 0 {
                            return Err(FsError::io(std::io::Error::last_os_error()));
                        }
                        // SAFETY: `raw_pfd` is a freshly opened `O_PATH` descriptor owned solely by `OwnedFd`.
                        let pfd = unsafe { OwnedFd::from_raw_fd(raw_pfd) };
                        let pst = fstat_fd(pfd.as_raw_fd()).map_err(FsError::io)?;
                        if stat_key(&pst) != expected_key
                            || stat_file_type(&pst) == FileType::Symlink
                        {
                            return Err(FsError::io(std::io::Error::from_raw_os_error(
                                libc::ESTALE,
                            )));
                        }
                        let proc_fd =
                            std::ffi::CString::new(format!("/proc/self/fd/{}", pfd.as_raw_fd()))
                                .map_err(|_| {
                                    FsError::InvalidPath("invalid procfs fd path".to_string())
                                })?;
                        // SAFETY: `proc_fd` names our own pinned non-symlink `O_PATH` descriptor.
                        if unsafe { libc::chmod(proc_fd.as_ptr(), (m & 0o7777) as libc::mode_t) }
                            != 0
                        {
                            return Err(FsError::io(std::io::Error::last_os_error()));
                        }
                    }
                }
                if uid.is_some() || gid.is_some() {
                    let u = uid.unwrap_or(-1_i32 as libc::uid_t);
                    let g = gid.unwrap_or(-1_i32 as libc::gid_t);
                    // SAFETY: `AT_SYMLINK_NOFOLLOW` changes ownership of the link/node itself.
                    if unsafe {
                        libc::fchownat(
                            parent_fd.as_raw_fd(),
                            leaf_cstr.as_ptr(),
                            u,
                            g,
                            libc::AT_SYMLINK_NOFOLLOW,
                        )
                    } != 0
                    {
                        return Err(FsError::io(std::io::Error::last_os_error()));
                    }
                }
                if let Some(ref ts) = times {
                    // SAFETY: `AT_SYMLINK_NOFOLLOW` updates timestamps on the link/node itself.
                    if unsafe {
                        libc::utimensat(
                            parent_fd.as_raw_fd(),
                            leaf_cstr.as_ptr(),
                            ts.as_ptr(),
                            libc::AT_SYMLINK_NOFOLLOW,
                        )
                    } != 0
                    {
                        return Err(FsError::io(std::io::Error::last_os_error()));
                    }
                }
            }
        }

        self.getattr(inode)
    }

    /// Reads a symbolic link via `readlinkat` without following symlinks.
    pub fn readlink(&self, inode: u64) -> Result<PathBuf> {
        let (parent_fd, leaf_cstr, expected_key, _) = self.resolve_parent_and_leaf(inode)?;
        let st = fstatat_nofollow(parent_fd.as_raw_fd(), &leaf_cstr).map_err(FsError::io)?;
        if stat_key(&st) != expected_key {
            return Err(FsError::io(std::io::Error::from_raw_os_error(libc::ESTALE)));
        }

        let mut buf = vec![0u8; libc::PATH_MAX as usize];
        // SAFETY: `parent_fd` is a live directory fd, `leaf_cstr` is NUL-terminated, and `buf` is writable.
        let n = unsafe {
            libc::readlinkat(
                parent_fd.as_raw_fd(),
                leaf_cstr.as_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
            )
        };
        if n < 0 {
            return Err(FsError::io(std::io::Error::last_os_error()));
        }
        buf.truncate(n as usize);
        Ok(PathBuf::from(OsStr::from_bytes(&buf)))
    }
}
