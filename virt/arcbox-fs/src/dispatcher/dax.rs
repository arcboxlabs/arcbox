use crate::passthrough::PassthroughFs;

/// Extension trait for `PassthroughFs` that adds DAX-specific operations.
///
/// Kept separate from `PassthroughFs` so that the general-purpose filesystem
/// abstraction stays free of DAX protocol concerns. Only `FuseDispatcher`
/// (and tests) need to call this method.
pub trait DaxFsExt {
    /// Opens a short-lived `File` for the given regular-file inode, for use in
    /// `FUSE_SETUPMAPPING` requests that carry the [`crate::fuse::FUSE_NO_FH`] sentinel.
    ///
    /// Resolves the inode via directory-FD anchored `openat(..., O_NOFOLLOW)`,
    /// rejects non-regular files and symlinks, and verifies the opened fd's
    /// `(st_dev, st_ino)` matches the tracked inode (`EIO` on TOCTOU mismatch).
    fn open_inode_for_dax(&self, inode: u64, writable: bool) -> std::io::Result<std::fs::File>;
}

impl DaxFsExt for PassthroughFs {
    fn open_inode_for_dax(&self, inode: u64, writable: bool) -> std::io::Result<std::fs::File> {
        self.open_regular_inode_for_dax(inode, writable)
    }
}
