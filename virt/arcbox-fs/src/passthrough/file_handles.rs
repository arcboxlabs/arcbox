use super::*;

impl PassthroughFs {
    fn clone_handle(&self, handle: u64) -> Result<(Arc<File>, bool, bool)> {
        let handles = self
            .handles
            .read()
            .map_err(|_| FsError::Cache("failed to acquire handle lock".to_string()))?;
        let data = handles.get(&handle).ok_or(FsError::InvalidHandle(handle))?;
        Ok((Arc::clone(&data.file), data.writable, data.host_append))
    }

    /// Opens a regular file using directory-FD anchored `openat(..., O_NOFOLLOW)`.
    ///
    /// # Errors
    ///
    /// - An I/O error wrapped in [`FsError::Common`] if the file cannot be opened
    /// - [`FsError::InvalidHandle`] if the inode is invalid
    pub fn open(&self, inode: u64, flags: u32) -> Result<u64> {
        if inode == Self::ROOT_INODE {
            return Err(FsError::io(std::io::Error::from_raw_os_error(libc::EISDIR)));
        }
        let (parent_fd, leaf_cstr, expected_key, expected_type) =
            self.resolve_parent_and_leaf(inode)?;
        match expected_type {
            FileType::Directory => {
                return Err(FsError::io(std::io::Error::from_raw_os_error(libc::EISDIR)));
            }
            FileType::Symlink => {
                return Err(FsError::io(std::io::Error::from_raw_os_error(libc::ELOOP)));
            }
            _ => {}
        }

        let host_flags = self.host_open_flags(flags, false);
        // SAFETY: `parent_fd` is a live directory fd, `leaf_cstr` is NUL-terminated, and `O_NOFOLLOW` blocks symlink traversal.
        let raw_fd = unsafe { libc::openat(parent_fd.as_raw_fd(), leaf_cstr.as_ptr(), host_flags) };
        if raw_fd < 0 {
            return Err(FsError::io(std::io::Error::last_os_error()));
        }
        // SAFETY: `raw_fd` is a freshly opened descriptor owned solely by `file`.
        let file = unsafe { File::from_raw_fd(raw_fd) };
        let st = fstat_fd(file.as_raw_fd()).map_err(FsError::io)?;
        if stat_key(&st) != expected_key
            || matches!(stat_file_type(&st), FileType::Directory | FileType::Symlink)
        {
            return Err(FsError::io(std::io::Error::from_raw_os_error(libc::ESTALE)));
        }

        let handle = self.alloc_handle();
        let handle_data = self.make_handle_data(file, inode, flags);
        {
            let mut handles = self
                .handles
                .write()
                .map_err(|_| FsError::Cache("failed to acquire handle lock".to_string()))?;
            handles.insert(handle, handle_data);
        }

        Ok(handle)
    }

    /// Opens a short-lived regular-file `File` for DAX `FUSE_NO_FH` mappings,
    /// using `openat(..., O_NOFOLLOW)` and verifying `(st_dev, st_ino)` and `S_ISREG`.
    pub(crate) fn open_regular_inode_for_dax(
        &self,
        inode: u64,
        writable: bool,
    ) -> std::io::Result<File> {
        let (expected_key, expected_type) = self.inode_identity(inode).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("inode {inode} not found in passthrough table"),
            )
        })?;
        if inode == Self::ROOT_INODE || expected_type != FileType::Regular {
            return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
        }

        let (parent_fd, leaf_cstr, _, _) = self
            .resolve_parent_and_leaf(inode)
            .map_err(|e| std::io::Error::from_raw_os_error(e.to_errno()))?;

        let access = if writable {
            libc::O_RDWR
        } else {
            libc::O_RDONLY
        };
        // SAFETY: `parent_fd` is a live directory fd and `O_NOFOLLOW` prevents following leaf symlinks.
        let raw_fd = unsafe {
            libc::openat(
                parent_fd.as_raw_fd(),
                leaf_cstr.as_ptr(),
                access | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if raw_fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `raw_fd` is a freshly opened descriptor owned solely by `file`.
        let file = unsafe { File::from_raw_fd(raw_fd) };
        let st = fstat_fd(file.as_raw_fd())?;
        if stat_file_type(&st) != FileType::Regular || stat_key(&st) != expected_key {
            tracing::warn!(
                inode,
                fd_dev = st.st_dev,
                fd_ino = st.st_ino,
                expected_dev = expected_key.dev,
                expected_ino = expected_key.ino,
                "TOCTOU mismatch or non-regular target: rejecting DAX mapping"
            );
            return Err(std::io::Error::from_raw_os_error(libc::EIO));
        }
        Ok(file)
    }

    /// Clones and verifies an open handle's `Arc<File>` for DAX mapping,
    /// pinning the fd alive across `DaxMapper::setup_mapping`.
    pub(crate) fn verified_handle_for_dax(
        &self,
        inode: u64,
        handle: u64,
        writable: bool,
    ) -> std::result::Result<Arc<File>, i32> {
        let (file, handle_ino, handle_writable) = {
            let handles = self.handles.read().map_err(|_| libc::EIO)?;
            let data = handles.get(&handle).ok_or(libc::EBADF)?;
            (Arc::clone(&data.file), data.inode, data.writable)
        };
        if handle_ino != inode {
            return Err(libc::EBADF);
        }
        if writable && !handle_writable {
            return Err(libc::EACCES);
        }
        let (expected_key, expected_type) = self.inode_identity(inode).ok_or(libc::EBADF)?;
        if inode == Self::ROOT_INODE || expected_type != FileType::Regular {
            return Err(libc::EINVAL);
        }
        let st = fstat_fd(file.as_raw_fd()).map_err(|e| e.raw_os_error().unwrap_or(libc::EIO))?;
        if stat_file_type(&st) != FileType::Regular || stat_key(&st) != expected_key {
            return Err(libc::EIO);
        }
        Ok(file)
    }

    /// Reads from a file at `offset` concurrently via `pread`.
    ///
    /// # Errors
    ///
    /// - An I/O error wrapped in [`FsError::Common`] if read fails
    /// - [`FsError::InvalidHandle`] if the handle is invalid
    pub fn read(&self, handle: u64, offset: u64, size: u32) -> Result<Vec<u8>> {
        let (file, _, _) = self.clone_handle(handle)?;

        let mut buf = vec![0u8; size as usize];
        let n = loop {
            match file.read_at(&mut buf, offset) {
                Ok(n) => break n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(FsError::io(e)),
            }
        };
        buf.truncate(n);

        Ok(buf)
    }

    /// Writes to a file at `offset` concurrently via `pwrite` (or atomic
    /// `write` when `O_APPEND` was negotiated without writeback cache).
    ///
    /// # Errors
    ///
    /// - An I/O error wrapped in [`FsError::Common`] if write fails
    /// - [`FsError::InvalidHandle`] if the handle is invalid
    pub fn write(&self, handle: u64, offset: u64, data: &[u8], _flags: u32) -> Result<u32> {
        let (file, _, host_append) = self.clone_handle(handle)?;

        let n = loop {
            let res = if host_append {
                (&*file).write(data)
            } else {
                file.write_at(data, offset)
            };
            match res {
                Ok(n) => break n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(FsError::io(e)),
            }
        };

        #[allow(clippy::cast_possible_truncation)]
        Ok(n as u32)
    }

    /// Flushes a file.
    ///
    /// # Errors
    ///
    /// - An I/O error wrapped in [`FsError::Common`] if flush fails
    /// - [`FsError::InvalidHandle`] if the handle is invalid
    pub fn flush(&self, handle: u64) -> Result<()> {
        let (file, _, _) = self.clone_handle(handle)?;
        (&*file).flush().map_err(FsError::io)
    }

    /// Syncs a file to disk.
    ///
    /// # Errors
    ///
    /// - An I/O error wrapped in [`FsError::Common`] if sync fails
    /// - [`FsError::InvalidHandle`] if the handle is invalid
    pub fn fsync(&self, handle: u64, datasync: bool) -> Result<()> {
        let (file, _, _) = self.clone_handle(handle)?;

        if datasync {
            file.sync_data().map_err(FsError::io)
        } else {
            file.sync_all().map_err(FsError::io)
        }
    }

    /// Releases (closes) a file handle.
    pub fn release(&self, handle: u64) -> Result<()> {
        let mut handles = self
            .handles
            .write()
            .map_err(|_| FsError::Cache("failed to acquire handle lock".to_string()))?;

        handles.remove(&handle);
        Ok(())
    }

    /// Returns the raw fd for an open file handle (for DAX mapping).
    pub fn get_file_raw_fd(&self, handle: u64) -> Option<std::os::unix::io::RawFd> {
        use std::os::unix::io::AsRawFd;
        let handles = self.handles.read().ok()?;
        handles.get(&handle).map(|h| h.file.as_raw_fd())
    }

    /// Seeks in a file (lseek).
    ///
    /// # Errors
    ///
    /// - An I/O error wrapped in [`FsError::Common`] if seek fails
    /// - [`FsError::InvalidPath`] if `whence` is not 0, 1, or 2
    /// - [`FsError::InvalidHandle`] if the handle is invalid
    pub fn lseek(&self, handle: u64, offset: i64, whence: u32) -> Result<u64> {
        let (file, _, _) = self.clone_handle(handle)?;

        let seek_from = match whence {
            0 => SeekFrom::Start(offset as u64), // SEEK_SET
            1 => SeekFrom::Current(offset),      // SEEK_CUR
            2 => SeekFrom::End(offset),          // SEEK_END
            _ => return Err(FsError::InvalidPath("invalid whence".to_string())),
        };

        (&*file).seek(seek_from).map_err(FsError::io)
    }

    /// Allocates space for a file.
    ///
    /// # Errors
    ///
    /// - An I/O error wrapped in [`FsError::Common`] if allocation fails
    /// - [`FsError::InvalidHandle`] if the handle is invalid
    #[cfg(target_os = "linux")]
    pub fn fallocate(&self, handle: u64, mode: u32, offset: u64, length: u64) -> Result<()> {
        use std::os::unix::io::AsRawFd;

        if length == 0 {
            return Err(FsError::io(std::io::Error::from_raw_os_error(libc::EINVAL)));
        }
        if offset
            .checked_add(length)
            .is_none_or(|end| i64::try_from(end).is_err())
        {
            return Err(FsError::io(std::io::Error::from_raw_os_error(libc::EFBIG)));
        }

        let (file, writable, _) = self.clone_handle(handle)?;
        if !writable {
            return Err(FsError::io(std::io::Error::from_raw_os_error(libc::EBADF)));
        }

        // SAFETY: `file` is kept open by `Arc<File>` and `offset`/`length` fit within `off_t`.
        #[allow(clippy::cast_possible_wrap)]
        let ret =
            unsafe { libc::fallocate(file.as_raw_fd(), mode as i32, offset as i64, length as i64) };

        if ret != 0 {
            Err(FsError::io(std::io::Error::last_os_error()))
        } else {
            Ok(())
        }
    }

    #[cfg(target_os = "macos")]
    pub fn fallocate(&self, handle: u64, mode: u32, offset: u64, length: u64) -> Result<()> {
        use std::os::unix::io::AsRawFd;

        use crate::fuse::falloc_flags::FALLOC_FL_KEEP_SIZE;

        if length == 0 {
            return Err(FsError::io(std::io::Error::from_raw_os_error(libc::EINVAL)));
        }
        let new_size = offset
            .checked_add(length)
            .filter(|&end| i64::try_from(end).is_ok())
            .ok_or_else(|| FsError::io(std::io::Error::from_raw_os_error(libc::EFBIG)))?;

        if (mode & !FALLOC_FL_KEEP_SIZE) != 0 {
            return Err(FsError::io(std::io::Error::from_raw_os_error(
                libc::EOPNOTSUPP,
            )));
        }

        let (file, writable, _) = self.clone_handle(handle)?;
        if !writable {
            return Err(FsError::io(std::io::Error::from_raw_os_error(libc::EBADF)));
        }

        let current_len = file.metadata().map_err(FsError::io)?.len();
        if new_size > current_len {
            let grow_bytes = (new_size - current_len) as libc::off_t;
            let mut store = libc::fstore_t {
                fst_flags: libc::F_ALLOCATEALL as libc::c_uint,
                fst_posmode: libc::F_PEOFPOSMODE,
                fst_offset: 0,
                fst_length: grow_bytes,
                fst_bytesalloc: 0,
            };
            // SAFETY: `file` owns a valid open fd and `store` is a valid `fstore_t` for `F_PREALLOCATE`.
            let ret = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_PREALLOCATE, &raw mut store) };
            if ret < 0 {
                let err = std::io::Error::last_os_error();
                if matches!(err.raw_os_error(), Some(libc::ENOSPC | libc::EDQUOT)) {
                    return Err(FsError::io(err));
                }
            }

            if (mode & FALLOC_FL_KEEP_SIZE) == 0 {
                file.set_len(new_size).map_err(FsError::io)?;
            }
        }

        Ok(())
    }
}
