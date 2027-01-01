use std::ffi::CString;

use super::fd_ops::DirFd;
use super::*;

fn validate_xattr_name(name: &OsStr) -> Result<CString> {
    if name.is_empty() {
        return Err(FsError::InvalidPath("empty xattr name".to_string()));
    }
    CString::new(name.as_bytes())
        .map_err(|_| FsError::InvalidPath("invalid xattr name".to_string()))
}

impl PassthroughFs {
    /// Opens a verified node descriptor without following symlinks (`O_SYMLINK` on macOS,
    /// `O_NOFOLLOW` on Linux) for `f*xattr` calls.
    fn open_xattr_fd(&self, inode: u64) -> Result<DirFd<'_>> {
        use std::os::fd::AsFd;

        if inode == Self::ROOT_INODE {
            return Ok(DirFd::Root(self.root_dir.as_fd()));
        }

        match self.resolve_parent_and_leaf(inode) {
            Ok((parent_fd, leaf_cstr, expected_key, _)) => {
                #[cfg(target_os = "macos")]
                let flags = libc::O_RDONLY | libc::O_SYMLINK | libc::O_NONBLOCK | libc::O_CLOEXEC;
                #[cfg(not(target_os = "macos"))]
                let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;

                // SAFETY: `parent_fd` is a live directory fd and `O_SYMLINK`/`O_NOFOLLOW` prevents following leaf symlinks.
                let raw = unsafe { libc::openat(parent_fd.as_raw_fd(), leaf_cstr.as_ptr(), flags) };
                if raw >= 0 {
                    // SAFETY: `raw` is a freshly opened descriptor owned solely by `OwnedFd`.
                    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
                    let st = fstat_fd(fd.as_raw_fd()).map_err(FsError::io)?;
                    if stat_key(&st) != expected_key {
                        return Err(FsError::io(std::io::Error::from_raw_os_error(libc::ESTALE)));
                    }
                    return Ok(DirFd::Owned(fd));
                }
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::NotFound
                    && let Some(open_file) = self.find_open_handle_file(inode)
                {
                    let dup = unsafe {
                        // SAFETY: `open_file` holds a live fd; `F_DUPFD_CLOEXEC` duplicates it safely.
                        libc::fcntl(open_file.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0)
                    };
                    if dup >= 0 {
                        // SAFETY: `dup` is a freshly duplicated fd owned solely by `OwnedFd`.
                        return Ok(DirFd::Owned(unsafe { OwnedFd::from_raw_fd(dup) }));
                    }
                }
                Err(FsError::io(err))
            }
            Err(e) => {
                if let Some(open_file) = self.find_open_handle_file(inode) {
                    let dup = unsafe {
                        // SAFETY: `open_file` holds a live fd; `F_DUPFD_CLOEXEC` duplicates it safely.
                        libc::fcntl(open_file.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0)
                    };
                    if dup >= 0 {
                        // SAFETY: `dup` is a freshly duplicated fd owned solely by `OwnedFd`.
                        return Ok(DirFd::Owned(unsafe { OwnedFd::from_raw_fd(dup) }));
                    }
                }
                Err(e)
            }
        }
    }

    /// Gets an extended attribute via `fgetxattr` without following symlinks.
    pub fn getxattr(&self, inode: u64, name: &OsStr, size: u32) -> Result<Vec<u8>> {
        let name_cstr = validate_xattr_name(name)?;
        let fd = self.open_xattr_fd(inode)?;

        if size == 0 {
            #[cfg(target_os = "macos")]
            // SAFETY: `fd` is a valid open descriptor and `name_cstr` is NUL-terminated.
            let ret = unsafe {
                libc::fgetxattr(
                    fd.as_raw_fd(),
                    name_cstr.as_ptr(),
                    std::ptr::null_mut(),
                    0,
                    0,
                    0,
                )
            };
            #[cfg(target_os = "linux")]
            // SAFETY: `fd` is a valid open descriptor and `name_cstr` is NUL-terminated.
            let ret = unsafe {
                libc::fgetxattr(fd.as_raw_fd(), name_cstr.as_ptr(), std::ptr::null_mut(), 0)
            };
            if ret < 0 {
                return Err(FsError::io(std::io::Error::last_os_error()));
            }
            Ok(vec![0u8; ret as usize])
        } else {
            let mut buf = vec![0u8; size as usize];
            #[cfg(target_os = "macos")]
            // SAFETY: `fd` is a valid open descriptor, `name_cstr` is NUL-terminated, and `buf` has `size` writable bytes.
            let ret = unsafe {
                libc::fgetxattr(
                    fd.as_raw_fd(),
                    name_cstr.as_ptr(),
                    buf.as_mut_ptr().cast(),
                    size as usize,
                    0,
                    0,
                )
            };
            #[cfg(target_os = "linux")]
            // SAFETY: `fd` is a valid open descriptor, `name_cstr` is NUL-terminated, and `buf` has `size` writable bytes.
            let ret = unsafe {
                libc::fgetxattr(
                    fd.as_raw_fd(),
                    name_cstr.as_ptr(),
                    buf.as_mut_ptr().cast(),
                    size as usize,
                )
            };
            if ret < 0 {
                return Err(FsError::io(std::io::Error::last_os_error()));
            }
            buf.truncate(ret as usize);
            Ok(buf)
        }
    }

    /// Lists extended attribute names via `flistxattr` without following symlinks.
    pub fn listxattr(&self, inode: u64, size: u32) -> Result<Vec<u8>> {
        let fd = self.open_xattr_fd(inode)?;

        if size == 0 {
            #[cfg(target_os = "macos")]
            // SAFETY: `fd` is a valid open descriptor; null buffer queries required byte count.
            let ret = unsafe { libc::flistxattr(fd.as_raw_fd(), std::ptr::null_mut(), 0, 0) };
            #[cfg(target_os = "linux")]
            // SAFETY: `fd` is a valid open descriptor; null buffer queries required byte count.
            let ret = unsafe { libc::flistxattr(fd.as_raw_fd(), std::ptr::null_mut(), 0) };
            if ret < 0 {
                return Err(FsError::io(std::io::Error::last_os_error()));
            }
            Ok(vec![0u8; ret as usize])
        } else {
            let mut buf = vec![0u8; size as usize];
            #[cfg(target_os = "macos")]
            // SAFETY: `fd` is a valid open descriptor and `buf` has `size` writable bytes.
            let ret = unsafe {
                libc::flistxattr(fd.as_raw_fd(), buf.as_mut_ptr().cast(), size as usize, 0)
            };
            #[cfg(target_os = "linux")]
            // SAFETY: `fd` is a valid open descriptor and `buf` has `size` writable bytes.
            let ret =
                unsafe { libc::flistxattr(fd.as_raw_fd(), buf.as_mut_ptr().cast(), size as usize) };
            if ret < 0 {
                return Err(FsError::io(std::io::Error::last_os_error()));
            }
            buf.truncate(ret as usize);
            Ok(buf)
        }
    }

    /// Sets an extended attribute via `fsetxattr` without following symlinks.
    pub fn setxattr(&self, inode: u64, name: &OsStr, value: &[u8], flags: u32) -> Result<()> {
        const LINUX_XATTR_CREATE: u32 = 0x1;
        const LINUX_XATTR_REPLACE: u32 = 0x2;

        if (flags & !(LINUX_XATTR_CREATE | LINUX_XATTR_REPLACE)) != 0
            || (flags & (LINUX_XATTR_CREATE | LINUX_XATTR_REPLACE))
                == (LINUX_XATTR_CREATE | LINUX_XATTR_REPLACE)
        {
            return Err(FsError::io(std::io::Error::from_raw_os_error(libc::EINVAL)));
        }

        let name_cstr = validate_xattr_name(name)?;
        let fd = self.open_xattr_fd(inode)?;

        #[cfg(target_os = "macos")]
        let ret = {
            let mut opts: libc::c_int = 0;
            if (flags & LINUX_XATTR_CREATE) != 0 {
                opts |= libc::XATTR_CREATE;
            }
            if (flags & LINUX_XATTR_REPLACE) != 0 {
                opts |= libc::XATTR_REPLACE;
            }
            // SAFETY: `fd` is a valid open descriptor (opened with `O_SYMLINK`), `name_cstr` is NUL-terminated, and `value` is live.
            unsafe {
                libc::fsetxattr(
                    fd.as_raw_fd(),
                    name_cstr.as_ptr(),
                    value.as_ptr().cast(),
                    value.len(),
                    0,
                    opts,
                )
            }
        };

        #[cfg(target_os = "linux")]
        // SAFETY: `fd` is a valid open descriptor, `name_cstr` is NUL-terminated, and `value` is live.
        let ret = unsafe {
            libc::fsetxattr(
                fd.as_raw_fd(),
                name_cstr.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                flags as libc::c_int,
            )
        };

        if ret != 0 {
            Err(FsError::io(std::io::Error::last_os_error()))
        } else {
            Ok(())
        }
    }

    /// Removes an extended attribute via `fremovexattr` without following symlinks.
    pub fn removexattr(&self, inode: u64, name: &OsStr) -> Result<()> {
        let name_cstr = validate_xattr_name(name)?;
        let fd = self.open_xattr_fd(inode)?;

        #[cfg(target_os = "macos")]
        // SAFETY: `fd` is a valid open descriptor and `name_cstr` is NUL-terminated.
        let ret = unsafe { libc::fremovexattr(fd.as_raw_fd(), name_cstr.as_ptr(), 0) };
        #[cfg(target_os = "linux")]
        // SAFETY: `fd` is a valid open descriptor and `name_cstr` is NUL-terminated.
        let ret = unsafe { libc::fremovexattr(fd.as_raw_fd(), name_cstr.as_ptr()) };

        if ret != 0 {
            Err(FsError::io(std::io::Error::last_os_error()))
        } else {
            Ok(())
        }
    }

    /// Gets filesystem statistics via `fstatfs` on the anchored share root fd.
    pub fn statfs(&self) -> Result<crate::fuse::StatFs> {
        // SAFETY: `libc::statfs` is a C struct valid when zero-initialized.
        let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
        // SAFETY: `self.root_dir` owns a live directory fd and `stat` is writable.
        let ret = unsafe { libc::fstatfs(self.root_dir.as_raw_fd(), &raw mut stat) };
        if ret != 0 {
            return Err(FsError::io(std::io::Error::last_os_error()));
        }

        #[allow(
            clippy::cast_sign_loss,
            clippy::cast_possible_truncation,
            clippy::unnecessary_cast
        )]
        Ok(crate::fuse::StatFs {
            blocks: stat.f_blocks as u64,
            bfree: stat.f_bfree as u64,
            bavail: stat.f_bavail as u64,
            files: stat.f_files as u64,
            ffree: stat.f_ffree as u64,
            bsize: stat.f_bsize as u32,
            namelen: 255,
            frsize: stat.f_bsize as u32,
        })
    }

    /// Checks file access permissions without traversing symlinks.
    pub fn access(&self, inode: u64, mask: u32) -> Result<()> {
        #[allow(clippy::cast_possible_wrap)]
        let raw_mask = mask as libc::c_int;

        if inode == Self::ROOT_INODE {
            // SAFETY: `self.root_dir` is a live directory fd and `c"."` is NUL-terminated.
            let ret =
                unsafe { libc::faccessat(self.root_dir.as_raw_fd(), c".".as_ptr(), raw_mask, 0) };
            if ret != 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EACCES) {
                    return Err(FsError::permission_denied(self.root.display().to_string()));
                }
                return Err(FsError::io(err));
            }
            return Ok(());
        }

        let (parent_fd, leaf_cstr, expected_key, _) = self.resolve_parent_and_leaf(inode)?;
        let st = fstatat_nofollow(parent_fd.as_raw_fd(), &leaf_cstr).map_err(FsError::io)?;
        if stat_key(&st) != expected_key {
            return Err(FsError::io(std::io::Error::from_raw_os_error(libc::ESTALE)));
        }
        // Symlinks always carry 0777 mode; never invoke `faccessat` on a symlink leaf
        // because POSIX `faccessat` follows the target and would probe host paths outside the root.
        if stat_file_type(&st) == FileType::Symlink {
            return Ok(());
        }

        // SAFETY: `parent_fd` is a live directory fd and `leaf_cstr` was verified non-symlink.
        let ret =
            unsafe { libc::faccessat(parent_fd.as_raw_fd(), leaf_cstr.as_ptr(), raw_mask, 0) };
        if ret != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EACCES) {
                Err(FsError::permission_denied(
                    leaf_cstr.to_string_lossy().into_owned(),
                ))
            } else {
                Err(FsError::io(err))
            }
        } else {
            Ok(())
        }
    }
}
