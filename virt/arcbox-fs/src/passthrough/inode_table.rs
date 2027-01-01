use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::types::FileType;

/// Uniquely identifies a host filesystem object across devices.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct InodeKey {
    pub dev: u64,
    pub ino: u64,
}

/// Metadata tracked for each active FUSE inode.
#[derive(Debug)]
pub(super) struct InodeData {
    /// Known relative paths under the share root (multiple entries for hard links).
    pub(super) paths: Vec<PathBuf>,
    /// Lookup reference count managed by FUSE `LOOKUP` / `READDIRPLUS` / `FORGET`.
    pub(super) refcount: AtomicU64,
    /// File type captured at registration time.
    pub(super) file_type: FileType,
    /// Host `(st_dev, st_ino)` captured at registration time for TOCTOU verification.
    pub(super) key: InodeKey,
}

impl InodeData {
    pub(super) fn new(path: PathBuf, file_type: FileType, key: InodeKey) -> Self {
        Self {
            paths: vec![path],
            refcount: AtomicU64::new(1),
            file_type,
            key,
        }
    }

    pub(super) fn inc_ref(&self) {
        self.refcount.fetch_add(1, Ordering::AcqRel);
    }

    pub(super) fn primary_path(&self) -> Option<&Path> {
        self.paths.first().map(PathBuf::as_path)
    }
}

/// Synchronized inode table with `O(1)` reverse indexes by `(st_dev, st_ino)` and relative path.
#[derive(Debug)]
pub(super) struct InodeTable {
    pub(super) entries: HashMap<u64, InodeData>,
    pub(super) key_index: HashMap<InodeKey, u64>,
    pub(super) path_index: HashMap<PathBuf, u64>,
}

fn rewrite_prefix(path: &Path, old_prefix: &Path, new_prefix: &Path) -> Option<PathBuf> {
    let rest = path.strip_prefix(old_prefix).ok()?;
    if rest.as_os_str().is_empty() {
        Some(new_prefix.to_path_buf())
    } else {
        Some(new_prefix.join(rest))
    }
}

impl InodeTable {
    pub(super) fn with_root(root_id: u64, root_key: InodeKey) -> Self {
        let root_path = PathBuf::new();
        Self {
            entries: HashMap::from([(
                root_id,
                InodeData::new(root_path.clone(), FileType::Directory, root_key),
            )]),
            key_index: HashMap::from([(root_key, root_id)]),
            path_index: HashMap::from([(root_path, root_id)]),
        }
    }

    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(super) fn register_or_inc(
        &mut self,
        alloc_id: impl FnOnce() -> u64,
        rel_path: PathBuf,
        file_type: FileType,
        key: InodeKey,
    ) -> u64 {
        if let Some(&existing) = self.key_index.get(&key)
            && let Some(data) = self.entries.get_mut(&existing)
        {
            data.inc_ref();
            if !data.paths.contains(&rel_path) {
                data.paths.push(rel_path.clone());
            }
            self.path_index.insert(rel_path, existing);
            return existing;
        }
        let inode = alloc_id();
        self.path_index.insert(rel_path.clone(), inode);
        self.key_index.insert(key, inode);
        self.entries
            .insert(inode, InodeData::new(rel_path, file_type, key));
        inode
    }

    pub(super) fn add_link_alias(&mut self, inode: u64, rel_path: PathBuf) {
        if let Some(data) = self.entries.get_mut(&inode) {
            data.inc_ref();
            if !data.paths.contains(&rel_path) {
                data.paths.push(rel_path.clone());
            }
            self.path_index.insert(rel_path, inode);
        }
    }

    pub(super) fn detach_path(&mut self, rel_path: &Path) {
        if let Some(ino) = self.path_index.remove(rel_path)
            && let Some(data) = self.entries.get_mut(&ino)
        {
            data.paths.retain(|p| p != rel_path);
        }
    }

    pub(super) fn cascade_rename(&mut self, old_rel: &Path, new_rel: &Path, exchange: bool) {
        if old_rel == new_rel {
            return;
        }
        if !exchange {
            let displaced: Vec<PathBuf> = self
                .path_index
                .keys()
                .filter(|p| !p.as_os_str().is_empty() && p.starts_with(new_rel))
                .cloned()
                .collect();
            for p in displaced {
                self.detach_path(&p);
            }
        }
        let affected: Vec<(PathBuf, u64)> = self
            .path_index
            .iter()
            .filter(|(p, _)| {
                !p.as_os_str().is_empty()
                    && (p.starts_with(old_rel) || (exchange && p.starts_with(new_rel)))
            })
            .map(|(p, &ino)| (p.clone(), ino))
            .collect();
        for (old_p, _) in &affected {
            self.path_index.remove(old_p);
        }
        for (old_p, ino) in affected {
            let Some(updated) = rewrite_prefix(&old_p, old_rel, new_rel).or_else(|| {
                exchange
                    .then(|| rewrite_prefix(&old_p, new_rel, old_rel))
                    .flatten()
            }) else {
                continue;
            };
            if let Some(data) = self.entries.get_mut(&ino) {
                for slot in &mut data.paths {
                    if *slot == old_p {
                        slot.clone_from(&updated);
                    }
                }
            }
            self.path_index.insert(updated, ino);
        }
    }

    pub(super) fn remove_if_unreferenced(&mut self, root_id: u64, inode: u64) -> bool {
        if inode == root_id
            || self
                .entries
                .get(&inode)
                .is_none_or(|d| d.refcount.load(Ordering::Acquire) != 0)
        {
            return false;
        }
        let Some(removed) = self.entries.remove(&inode) else {
            return false;
        };
        if self.key_index.get(&removed.key) == Some(&inode) {
            self.key_index.remove(&removed.key);
        }
        for path in &removed.paths {
            if self.path_index.get(path) == Some(&inode) {
                self.path_index.remove(path);
            }
        }
        true
    }

    pub(super) fn retain_only_root(&mut self, root_id: u64) {
        let root_key = self.entries.get(&root_id).map(|d| d.key);
        self.entries.retain(|&ino, _| ino == root_id);
        self.key_index.clear();
        self.path_index.clear();
        if let Some(key) = root_key {
            self.key_index.insert(key, root_id);
            self.path_index.insert(PathBuf::new(), root_id);
        }
    }
}
