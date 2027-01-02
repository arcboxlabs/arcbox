//! The machine's root as an NFSv3 filesystem.
//!
//! Every operation resolves its handle to a path through the [`IdTable`]
//! and then does what the host asked with plain `std::fs` calls, as root
//! and without following symlinks, on tokio's blocking pool. The agent is
//! root, so permission bits never refuse an operation here: the host's
//! machine is the host's. Ownership on the wire goes through the
//! [`IdMap`]; see `attr`.
//!
//! Two things the export hides: `/arcbox`, ArcBox's own VirtioFS share of
//! the host's data directory — exporting it would hand the host its own
//! disk images back through two filesystems, and Finder or `du` would
//! happily read them — and `.arcbox-xattrs`, the side store of attributes
//! too big for an inode, in any directory. The one thing it keeps out is
//! the Mac's AppleDouble `._` files; see `sidecar`.

mod sidecar;
mod write;

use std::ffi::{OsStr, OsString};
use std::fs::{Metadata, OpenOptions};
use std::io;
use std::ops::Deref;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::{FileExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use nfs3_server::nfs3_types::nfs3::{fattr3, filename3, nfspath3, nfsstat3};
use nfs3_server::vfs::{
    DirEntryPlus, FileHandleU64, NextResult, NfsReadFileSystem, ReadDirPlusIterator,
};

use self::sidecar::{Images, SIDE_STORE_DIR, Store, is_sidecar_name};
use super::attr::{IdMap, fattr3_from_metadata, nfs_error};
use super::ids::{IdTable, ROOT};

/// Root entries the export does not show; see the module docs.
const HIDDEN_ROOT_ENTRIES: &[&str] = &["arcbox"];

/// The machine root served over NFS: a handle on shared state, so the
/// sidecar retirement task holds one next to the server's.
#[derive(Clone)]
pub struct MachineRoot {
    state: Arc<State>,
}

pub struct State {
    root: PathBuf,
    arcbox_dev: Option<u64>,
    ids: Mutex<IdTable>,
    images: Mutex<Images>,
    map: IdMap,
    store: Store,
}

impl Deref for MachineRoot {
    type Target = State;

    fn deref(&self) -> &State {
        &self.state
    }
}

impl MachineRoot {
    pub fn new(root: PathBuf, map: IdMap) -> Self {
        Self::with_store(root, map, Store::BTRFS)
    }

    /// With the attribute store's split chosen, for a filesystem that is
    /// not a machine's btrfs.
    fn with_store(root: PathBuf, map: IdMap, store: Store) -> Self {
        let arcbox_dev = std::fs::metadata(&root)
            .ok()
            .zip(std::fs::metadata(root.join("arcbox")).ok())
            .and_then(|(root_meta, arcbox_meta)| {
                (arcbox_meta.dev() != root_meta.dev()).then_some(arcbox_meta.dev())
            });
        Self {
            state: Arc::new(State {
                root,
                arcbox_dev,
                ids: Mutex::new(IdTable::new()),
                images: Mutex::new(Images::default()),
                map,
                store,
            }),
        }
    }

    fn is_arcbox_target(&self, path: &Path, meta: &Metadata) -> bool {
        let arcbox_root = self.root.join("arcbox");
        if path == arcbox_root || path.starts_with(&arcbox_root) {
            return true;
        }
        if self.arcbox_dev.is_some_and(|dev| meta.dev() == dev) {
            return true;
        }
        if !meta.file_type().is_symlink()
            && let (Ok(canon_path), Ok(canon_arcbox)) = (
                std::fs::canonicalize(path),
                std::fs::canonicalize(&arcbox_root),
            )
            && (canon_path == canon_arcbox || canon_path.starts_with(&canon_arcbox))
        {
            return true;
        }
        false
    }

    /// Verify every component from `self.root` down to `dir` is a real
    /// non-symlink directory outside `/arcbox`.
    pub(super) fn check_dir_no_symlinks(&self, dir: &Path) -> io::Result<()> {
        let rel = dir
            .strip_prefix(&self.root)
            .map_err(|_| io::Error::from_raw_os_error(libc::EACCES))?;
        let mut cur = self.root.clone();
        let root_meta = std::fs::symlink_metadata(&cur)?;
        if !root_meta.file_type().is_dir() || root_meta.file_type().is_symlink() {
            return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
        }
        for comp in rel.components() {
            cur.push(comp);
            let meta = std::fs::symlink_metadata(&cur)?;
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
            }
            if self.is_arcbox_target(&cur, &meta) {
                return Err(io::Error::from_raw_os_error(libc::ENOENT));
            }
        }
        Ok(())
    }

    /// Verify `path`'s ancestor directories contain no symlinks and inspect
    /// the leaf without following symlinks, hiding `/arcbox` aliases.
    pub(super) fn check_entry_path(
        &self,
        path: &Path,
        allow_symlink_leaf: bool,
    ) -> io::Result<Option<Metadata>> {
        if path != self.root {
            let parent = path
                .parent()
                .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
            self.check_dir_no_symlinks(parent)?;
        }
        match std::fs::symlink_metadata(path) {
            Ok(meta) => {
                if self.is_arcbox_target(path, &meta) {
                    return Err(io::Error::from_raw_os_error(libc::ENOENT));
                }
                if !allow_symlink_leaf && meta.file_type().is_symlink() {
                    return Err(io::Error::from_raw_os_error(libc::EINVAL));
                }
                Ok(Some(meta))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn ids(&self) -> MutexGuard<'_, IdTable> {
        // The table is only ever mutated between awaits, so a panic while
        // holding the lock leaves it consistent enough to keep serving.
        self.ids.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The path a handle names, or `NFS3ERR_STALE` for one the table has
    /// never issued or has forgotten.
    fn path_of(&self, id: u64) -> Result<PathBuf, nfsstat3> {
        self.ids()
            .path(&self.root, id)
            .ok_or(nfsstat3::NFS3ERR_STALE)
    }

    /// The path of `name` inside directory `dirid`; a hidden entry does
    /// not exist as far as the host can tell.
    fn child_path(&self, dirid: u64, name: &OsStr) -> Result<PathBuf, nfsstat3> {
        if is_hidden(dirid, name) {
            return Err(nfsstat3::NFS3ERR_NOENT);
        }
        Ok(self.path_of(dirid)?.join(name))
    }

    fn handle_for(&self, dirid: u64, name: &OsStr) -> FileHandleU64 {
        FileHandleU64::new(self.ids().child(dirid, name))
    }

    /// Resolves a freshly created object: its id and its attributes.
    async fn created(
        &self,
        dirid: u64,
        name: OsString,
        path: PathBuf,
    ) -> Result<(FileHandleU64, fattr3), nfsstat3> {
        let map = self.map;
        let meta = blocking(move || std::fs::symlink_metadata(&path)).await?;
        let id = self.ids().child(dirid, &name);
        Ok((FileHandleU64::new(id), fattr3_from_metadata(id, &meta, map)))
    }
}

fn is_hidden(dirid: u64, name: &OsStr) -> bool {
    name == SIDE_STORE_DIR
        || (dirid == ROOT
            && HIDDEN_ROOT_ENTRIES
                .iter()
                .any(|hidden| OsStr::new(hidden) == name))
}

/// A name nothing may be created under: the side store and hidden root shares.
fn reserved(dirid: u64, name: &OsStr) -> Result<(), nfsstat3> {
    if is_hidden(dirid, name) {
        return Err(nfsstat3::NFS3ERR_ACCES);
    }
    Ok(())
}

/// A filename the host sent, as a path component: one component, so no
/// separator, no NUL, and neither of the two directory aliases, which
/// `lookup` resolves itself and nothing else may name.
fn component(name: &filename3<'_>) -> Result<OsString, nfsstat3> {
    let bytes = name.as_ref();
    if bytes.is_empty()
        || bytes == b"."
        || bytes == b".."
        || bytes.contains(&b'/')
        || bytes.contains(&0)
    {
        return Err(nfsstat3::NFS3ERR_INVAL);
    }
    Ok(OsStr::from_bytes(bytes).to_owned())
}

/// Whether anything is at `path`, a symlink included.
async fn on_disk(path: PathBuf) -> Result<bool, nfsstat3> {
    match blocking(move || std::fs::symlink_metadata(&path)).await {
        Ok(_) => Ok(true),
        Err(nfsstat3::NFS3ERR_NOENT) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Runs a filesystem operation on the blocking pool.
async fn blocking<T, F>(op: F) -> Result<T, nfsstat3>
where
    T: Send + 'static,
    F: FnOnce() -> io::Result<T> + Send + 'static,
{
    match tokio::task::spawn_blocking(op).await {
        Ok(result) => result.map_err(|e| nfs_error(&e)),
        Err(e) => {
            tracing::error!(error = %e, "machine export: filesystem task failed");
            Err(nfsstat3::NFS3ERR_SERVERFAULT)
        }
    }
}

/// One directory listing, sorted by id so a client can resume after the
/// last cookie it saw even when the directory changed in between.
pub struct Listing {
    entries: std::vec::IntoIter<DirEntryPlus<FileHandleU64>>,
}

impl ReadDirPlusIterator<FileHandleU64> for Listing {
    #[allow(clippy::unused_async_trait_impl)]
    async fn next(&mut self) -> NextResult<DirEntryPlus<FileHandleU64>> {
        self.entries.next().map_or(NextResult::Eof, NextResult::Ok)
    }
}

impl NfsReadFileSystem for MachineRoot {
    type Handle = FileHandleU64;

    fn root_dir(&self) -> Self::Handle {
        FileHandleU64::new(ROOT)
    }

    async fn lookup(
        &self,
        dirid: &Self::Handle,
        filename: &filename3<'_>,
    ) -> Result<Self::Handle, nfsstat3> {
        let dirid = dirid.as_u64();
        match filename.as_ref() {
            b"." => return Ok(FileHandleU64::new(dirid)),
            b".." => {
                return self
                    .ids()
                    .parent(dirid)
                    .map(FileHandleU64::new)
                    .ok_or(nfsstat3::NFS3ERR_STALE);
            }
            _ => {}
        }
        let name = component(filename)?;
        let path = self.child_path(dirid, &name)?;
        if is_sidecar_name(&name) {
            let fs = self.clone();
            let dir_path = self.path_of(dirid)?;
            blocking(move || fs.check_dir_no_symlinks(&dir_path)).await?;
            return self.lookup_sidecar(dirid, &name, &path).await;
        }
        let fs = self.clone();
        blocking(move || {
            fs.check_entry_path(&path, true)?
                .ok_or_else(|| io::Error::from_raw_os_error(libc::ENOENT))
        })
        .await?;
        Ok(self.handle_for(dirid, &name))
    }

    async fn getattr(&self, id: &Self::Handle) -> Result<fattr3, nfsstat3> {
        let id = id.as_u64();
        if let Some(sidecar) = self.sidecar_of(id).await? {
            return self.sidecar_attr(&sidecar).await;
        }
        let path = self.path_of(id)?;
        let map = self.map;
        let fs = self.clone();
        let meta = blocking(move || {
            fs.check_entry_path(&path, true)?
                .ok_or_else(|| io::Error::from_raw_os_error(libc::ENOENT))
        })
        .await?;
        Ok(fattr3_from_metadata(id, &meta, map))
    }

    async fn read(
        &self,
        id: &Self::Handle,
        offset: u64,
        count: u32,
    ) -> Result<(Vec<u8>, bool), nfsstat3> {
        let id = id.as_u64();
        if let Some(sidecar) = self.sidecar_of(id).await? {
            return self.read_sidecar(&sidecar, offset, count).await;
        }
        let path = self.path_of(id)?;
        let fs = self.clone();
        blocking(move || {
            fs.check_entry_path(&path, false)?
                .ok_or_else(|| io::Error::from_raw_os_error(libc::ENOENT))?;
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&path)?;
            let len = file.metadata()?.len();
            let available = len.saturating_sub(offset).min(u64::from(count));
            let mut buf = vec![
                0u8;
                usize::try_from(available)
                    .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?
            ];
            let mut filled = 0;
            while filled < buf.len() {
                let n = file.read_at(&mut buf[filled..], offset + filled as u64)?;
                if n == 0 {
                    break;
                }
                filled += n;
            }
            buf.truncate(filled);
            let eof = offset.saturating_add(filled as u64) >= len;
            Ok((buf, eof))
        })
        .await
    }

    async fn readdirplus(
        &self,
        dirid: &Self::Handle,
        cookie: u64,
    ) -> Result<impl ReadDirPlusIterator<Self::Handle>, nfsstat3> {
        let dirid = dirid.as_u64();
        let dir = self.path_of(dirid)?;
        let fs = self.clone();
        let entries = blocking(move || {
            fs.check_dir_no_symlinks(&dir)?;
            let mut out = Vec::new();
            for entry in std::fs::read_dir(&dir)? {
                let entry = entry?;
                // `DirEntry::metadata` does not follow symlinks.
                let meta = entry.metadata()?;
                let name = entry.file_name();
                if fs.is_arcbox_target(&dir.join(&name), &meta) {
                    continue;
                }
                out.push((name, meta));
            }
            Ok(out)
        })
        .await?;
        let map = self.map;
        let mut listing: Vec<DirEntryPlus<FileHandleU64>> = {
            let mut ids = self.ids();
            entries
                .into_iter()
                .filter(|(name, _)| !is_hidden(dirid, name))
                .map(|(name, meta)| {
                    let id = ids.child(dirid, &name);
                    DirEntryPlus {
                        fileid: id,
                        name: filename3::from(name.into_vec()),
                        cookie: id,
                        name_attributes: Some(fattr3_from_metadata(id, &meta, map)),
                        name_handle: Some(FileHandleU64::new(id)),
                    }
                })
                .filter(|entry| entry.cookie > cookie)
                .collect()
        };
        listing.sort_by_key(|entry| entry.cookie);
        Ok(Listing {
            entries: listing.into_iter(),
        })
    }

    async fn readlink(&self, id: &Self::Handle) -> Result<nfspath3<'_>, nfsstat3> {
        let id = id.as_u64();
        if self.sidecar_of(id).await?.is_some() {
            return Err(nfsstat3::NFS3ERR_INVAL);
        }
        let path = self.path_of(id)?;
        let fs = self.clone();
        let target = blocking(move || {
            fs.check_entry_path(&path, true)?
                .ok_or_else(|| io::Error::from_raw_os_error(libc::ENOENT))?;
            std::fs::read_link(&path)
        })
        .await?;
        Ok(nfspath3::from(target.into_os_string().into_vec()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_component_is_one_plain_name() {
        for ok in ["hosts", "a b", ".hidden", "é"] {
            assert!(component(&filename3::from(ok.as_bytes())).is_ok(), "{ok}");
        }
        for bad in ["", ".", "..", "a/b", "a\0b"] {
            assert_eq!(
                component(&filename3::from(bad.as_bytes())),
                Err(nfsstat3::NFS3ERR_INVAL),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn the_root_hides_arcbox_and_every_directory_its_side_store() {
        assert!(is_hidden(ROOT, OsStr::new("arcbox")));
        assert!(!is_hidden(ROOT, OsStr::new("etc")));
        assert!(!is_hidden(ROOT + 1, OsStr::new("arcbox")));
        assert!(is_hidden(ROOT + 1, OsStr::new(SIDE_STORE_DIR)));
        assert_eq!(
            reserved(ROOT + 1, OsStr::new(SIDE_STORE_DIR)),
            Err(nfsstat3::NFS3ERR_ACCES)
        );
        assert_eq!(
            reserved(ROOT, OsStr::new("arcbox")),
            Err(nfsstat3::NFS3ERR_ACCES)
        );
        assert_eq!(reserved(ROOT + 1, OsStr::new("arcbox")), Ok(()));
    }

    #[tokio::test]
    async fn reads_past_the_end_are_short_and_final() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f"), b"abcdef").unwrap();
        let fs = MachineRoot::new(dir.path().to_path_buf(), IdMap::new(1, 1, 0, 0));
        let f = fs
            .lookup(&fs.root_dir(), &filename3::from(&b"f"[..]))
            .await
            .unwrap();
        assert_eq!(fs.read(&f, 4, 10).await.unwrap(), (b"ef".to_vec(), true));
        assert_eq!(fs.read(&f, 0, 3).await.unwrap(), (b"abc".to_vec(), false));
        assert_eq!(fs.read(&f, 100, 3).await.unwrap(), (Vec::new(), true));
    }
}
