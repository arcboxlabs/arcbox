use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};
use uuid::Uuid;

use crate::error::{Result, SnapshotError};
use crate::index::{CachedSnapshot, CatalogIndex, FileStamp};
pub use crate::validation::{MAX_SNAPSHOT_ID_LEN, validate_snapshot_id};
use crate::validation::{STAGING_SUFFIX, reject_symlink, validate_path_within_catalog_root};

/// Snapshot type — mirrors Firecracker terminology.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SnapshotType {
    /// Capture full memory + VM state.
    Full,
    /// Capture only dirty pages since the last snapshot.
    Diff,
}

/// VM geometry a memory snapshot was captured with.
///
/// A Firecracker memory snapshot restores only onto identical
/// vcpus/memory, so anything that restores a snapshot onto a caller-shaped
/// VM (template promotion, CORE-107) needs the capture-time geometry.
/// Absent on metas written before this field existed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotGeometry {
    pub vcpus: u32,
    pub memory_mib: u64,
}

/// Metadata stored alongside each snapshot on disk.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotMeta {
    /// Unique snapshot identifier.
    pub id: String,
    /// VM identifier this snapshot belongs to.
    pub vm_id: String,
    /// Optional human-readable label.
    pub name: Option<String>,
    /// Arbitrary key-value metadata, used for filtering in ListSnapshots.
    ///
    /// `serde(default)` so snapshots catalogued before labels existed still
    /// load (they read back as unlabelled).
    #[serde(default)]
    pub labels: HashMap<String, String>,
    pub snapshot_type: SnapshotType,
    /// Absolute path to the `vmstate` file.
    pub vmstate_path: PathBuf,
    /// Absolute path to the memory file (full snapshots only).
    pub mem_path: Option<PathBuf>,
    /// When the snapshot was created.
    pub created_at: DateTime<Utc>,
    /// Parent snapshot ID (diff chain).
    pub parent_id: Option<String>,
    /// Host-absolute kernel path (required for jailer-mode restore staging).
    #[serde(default)]
    pub kernel_path: Option<String>,
    /// Host-absolute rootfs path (required for jailer-mode restore staging).
    #[serde(default)]
    pub rootfs_path: Option<String>,
    /// Whether the origin guest ran the fixed invariant network identity
    /// (CORE-81): eth0 on the constant link-local address with the constant
    /// gateway, external identity applied host-side per TAP. A restore of such
    /// a snapshot needs zero guest-side network work. `serde(default)` so
    /// legacy snapshots read back `false` and keep the reconfig-RPC path.
    #[serde(default)]
    pub net_invariant: bool,
    /// Capture-time VM geometry. `serde(default)` so legacy metas read back
    /// `None` (consumers that need it reject with an actionable error).
    #[serde(default)]
    pub geometry: Option<SnapshotGeometry>,
    /// The checkpoint image's on-disk format, named by the driver that
    /// wrote it — a restore hands the image only to a driver that names the
    /// same format. Defaults to [`LEGACY_FORMAT`] for entries catalogued
    /// before the field existed.
    #[serde(default = "legacy_format")]
    pub format: String,
}

/// The image format of every entry catalogued before
/// [`SnapshotMeta::format`] was recorded.
///
/// Firecracker was the only VMM writing checkpoints then, so a `meta.json`
/// without the field is a Firecracker `vmstate` + `mem` pair.
pub const LEGACY_FORMAT: &str = "firecracker/v1";

fn legacy_format() -> String {
    LEGACY_FORMAT.to_owned()
}

/// Info returned to callers / gRPC layer.
#[derive(Debug, Clone)]
pub struct SnapshotInfo {
    pub id: String,
    pub vm_id: String,
    pub name: Option<String>,
    /// Arbitrary key-value metadata recorded at checkpoint time.
    pub labels: HashMap<String, String>,
    pub snapshot_type: SnapshotType,
    pub vmstate_path: PathBuf,
    pub mem_path: Option<PathBuf>,
    pub created_at: DateTime<Utc>,
}

impl From<&SnapshotMeta> for SnapshotInfo {
    fn from(m: &SnapshotMeta) -> Self {
        Self {
            id: m.id.clone(),
            vm_id: m.vm_id.clone(),
            name: m.name.clone(),
            labels: m.labels.clone(),
            snapshot_type: m.snapshot_type,
            vmstate_path: m.vmstate_path.clone(),
            mem_path: m.mem_path.clone(),
            created_at: m.created_at,
        }
    }
}

/// Name of the VM-state file inside a snapshot directory.
const VMSTATE_FILE: &str = "vmstate";

/// Name of the memory file inside a snapshot directory.
const MEM_FILE: &str = "mem";

fn secure_dir(path: &Path) -> Result<()> {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
        .map_err(SnapshotError::from)
}

fn sync_private_file(path: &Path) -> Result<()> {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(SnapshotError::from)?;
    std::fs::File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(SnapshotError::from)
}

fn write_private_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .map_err(SnapshotError::from)?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
        .map_err(SnapshotError::from)?;
    file.write_all(bytes).map_err(SnapshotError::from)?;
    file.sync_all().map_err(SnapshotError::from)
}

fn sync_dir(path: &Path) -> Result<()> {
    std::fs::File::open(path)
        .and_then(|dir| dir.sync_all())
        .map_err(SnapshotError::from)
}

/// Every regular file of the checkpoint image in snapshot directory `dir`,
/// recursively, without the catalog's own `meta.json`: what a checkpoint
/// occupies on disk, whichever driver wrote it.
///
/// # Errors
/// Fails when the directory cannot be read.
pub fn image_files(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in std::fs::read_dir(&next)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_symlink() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "symlink not permitted in snapshot image directory: {}",
                        entry.path().display()
                    ),
                ));
            }
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_file() && !(next == dir && entry.file_name() == "meta.json") {
                files.push(entry.path());
            }
        }
    }
    files.sort();
    Ok(files)
}

/// True when `path` is a published snapshot directory.
///
/// Staging directories are named `.{snapshot_id}.partial` and are not catalog
/// members until [`PendingSnapshot::commit`] renames them.
fn is_catalog_entry(path: &Path) -> bool {
    path.is_dir()
        && path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| !name.starts_with('.'))
}

/// What a caller knows about a snapshot before it is published.
///
/// The file layout (`vmstate`, `mem`) is the catalog's business, so it is not
/// part of this: [`PendingSnapshot::commit`] fills those paths in.
#[derive(Debug)]
pub struct SnapshotDraft {
    /// Optional human-readable label.
    pub name: Option<String>,
    /// Arbitrary key-value metadata carried onto the snapshot.
    pub labels: HashMap<String, String>,
    pub snapshot_type: SnapshotType,
    /// Parent snapshot ID (diff chain).
    pub parent_id: Option<String>,
    /// Host-absolute kernel path (required for jailer-mode restore staging).
    pub kernel_path: Option<String>,
    /// Host-absolute rootfs path (required for restore to rebuild the
    /// dm-snapshot origin).
    pub rootfs_path: Option<String>,
    /// Whether the origin guest ran the invariant network identity (CORE-81).
    pub net_invariant: bool,
    /// Capture-time VM geometry, when the producer knows it.
    pub geometry: Option<SnapshotGeometry>,
    /// The image format the producer wrote (see [`SnapshotMeta::format`]).
    pub format: String,
}

/// A snapshot being written, not yet part of the catalog.
///
/// Firecracker writes into [`Self::dir`], a staging directory that is
/// deliberately outside the catalog's namespace, and [`Self::commit`] writes
/// `meta.json` there and renames the whole directory into place. That single
/// atomic publish is what lets every reader assume a catalogued directory has
/// a readable record: a snapshot is either complete or not there at all.
///
/// Dropping without committing removes the staging directory, so a failed
/// checkpoint leaves neither a record-less entry nor a partial `vmstate`/`mem`
/// behind. A crash leaves the staging directory, which
/// [`SnapshotCatalog::sweep_incomplete`] reclaims on the next start.
pub struct PendingSnapshot<'a> {
    catalog: &'a SnapshotCatalog,
    vm_id: String,
    id: String,
    published: bool,
}

impl PendingSnapshot<'_> {
    /// Identifier the snapshot will carry once published.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Staging directory to write `vmstate` and `mem` into.
    pub fn dir(&self) -> PathBuf {
        self.catalog.staging_dir(&self.vm_id, &self.id)
    }

    /// Publish the snapshot: write the record, then rename it into the catalog.
    ///
    /// The `mem` file is recorded when the staging directory actually holds one
    /// (diff snapshots and jailer moves may not produce it).
    pub fn commit(mut self, draft: SnapshotDraft) -> Result<SnapshotMeta> {
        validate_snapshot_id(&self.vm_id)?;
        validate_snapshot_id(&self.id)?;
        if let Some(ref parent_id) = draft.parent_id {
            validate_snapshot_id(parent_id)?;
        }

        let staging = self.dir();
        let published = self.catalog.snapshot_dir(&self.vm_id, &self.id);
        reject_symlink(&self.catalog.root)?;
        reject_symlink(&self.catalog.vm_dir(&self.vm_id))?;
        reject_symlink(&staging)?;
        reject_symlink(&published)?;
        let has_mem = staging.join(MEM_FILE).exists();

        let meta = SnapshotMeta {
            id: self.id.clone(),
            vm_id: self.vm_id.clone(),
            name: draft.name,
            labels: draft.labels,
            snapshot_type: draft.snapshot_type,
            vmstate_path: published.join(VMSTATE_FILE),
            mem_path: has_mem.then(|| published.join(MEM_FILE)),
            created_at: Utc::now(),
            parent_id: draft.parent_id,
            kernel_path: draft.kernel_path,
            rootfs_path: draft.rootfs_path,
            net_invariant: draft.net_invariant,
            geometry: draft.geometry,
            format: draft.format,
        };

        // The image is whatever the driver wrote: Firecracker's `vmstate`
        // and `mem`, a VZ save, HV's state files. All of it becomes durable
        // and private before the snapshot is visible.
        let files = image_files(&staging).map_err(SnapshotError::from)?;
        if files.is_empty() {
            return Err(SnapshotError::Snapshot(format!(
                "checkpoint {} wrote no image files",
                self.id
            )));
        }
        for file in &files {
            sync_private_file(file)?;
            if let Some(parent) = file.parent()
                && parent != staging
            {
                secure_dir(parent)?;
                sync_dir(parent)?;
            }
        }
        let json = serde_json::to_vec_pretty(&meta)?;
        write_private_file(&SnapshotCatalog::meta_path(&staging), &json)?;
        secure_dir(&staging)?;
        sync_dir(&staging)?;
        {
            let mut index = self.catalog.write_index();
            std::fs::rename(&staging, &published).map_err(SnapshotError::from)?;
            self.published = true;
            if let Err(err) = self
                .catalog
                .validate_meta(&self.vm_id, &self.id, &published, &meta)
            {
                let _ = std::fs::remove_dir_all(&published);
                return Err(err);
            }
            let meta_stamp = FileStamp::probe(&SnapshotCatalog::meta_path(&published))?
                .ok_or_else(|| {
                    SnapshotError::Snapshot(format!(
                        "missing meta.json after publishing snapshot {}",
                        meta.id
                    ))
                })?;
            index.entries.insert(
                meta.id.clone(),
                CachedSnapshot {
                    meta: meta.clone(),
                    meta_stamp,
                },
            );
            index.vm_stamps.remove(&self.vm_id);
            index.root_stamp = None;
        }
        let owner = published.parent().expect("snapshot directory has an owner");
        sync_dir(owner).map_err(|error| {
            SnapshotError::Unavailable(format!(
                "snapshot {} is visible, but publish durability is unconfirmed: {error}",
                meta.id
            ))
        })?;

        info!(snapshot_id = %meta.id, vm_id = %meta.vm_id, "snapshot registered");
        Ok(meta)
    }
}

impl Drop for PendingSnapshot<'_> {
    fn drop(&mut self) {
        if self.published {
            return;
        }
        let dir = self.dir();
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => {
                info!(snapshot_id = %self.id, vm_id = %self.vm_id, "discarded incomplete snapshot");
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                warn!(path = %dir.display(), error = %e, "failed to discard incomplete snapshot");
            }
        }
    }
}

/// Manages the on-disk snapshot catalog for all VMs.
///
/// Layout:
/// ```text
/// {data_dir}/snapshots/{vm_id}/{snapshot_id}/
///     vmstate
///     mem          (full only)
///     meta.json
/// {data_dir}/snapshots/{vm_id}/.{snapshot_id}.partial/   (being written)
/// ```
///
/// Every catalogued directory carries a readable `meta.json`, because a
/// snapshot is written into a `.partial` staging directory and renamed in as a
/// whole (see [`PendingSnapshot`]). Readers therefore treat a missing or
/// unparseable record as corruption rather than as a normal lifecycle state.
pub struct SnapshotCatalog {
    root: PathBuf,
    /// Stamp-coherent in-memory metadata index keyed by `snapshot_id`, avoiding
    /// `read_dir` and `meta.json` parsing on unchanged warm lookups while
    /// detecting mutations made by sibling `SnapshotCatalog` instances.
    index: RwLock<CatalogIndex>,
}

impl SnapshotCatalog {
    /// Create a new catalog rooted at `{data_dir}/snapshots`, populating the
    /// in-memory metadata index from existing published snapshots on disk.
    ///
    /// Corrupt or invalid on-disk entries are logged and excluded from the
    /// in-memory index so a single damaged file cannot crash startup; use
    /// [`Self::try_new`] or [`Self::reload`] when strict failure on corrupt
    /// entries is desired.
    pub fn new(data_dir: &str) -> Self {
        let catalog = Self {
            root: PathBuf::from(data_dir).join("snapshots"),
            index: RwLock::new(CatalogIndex::default()),
        };
        catalog.populate_index_best_effort();
        catalog
    }

    /// Create a new catalog rooted at `{data_dir}/snapshots`, failing if any
    /// published snapshot directory on disk has corrupt or invalid metadata.
    pub fn try_new(data_dir: &str) -> Result<Self> {
        let catalog = Self {
            root: PathBuf::from(data_dir).join("snapshots"),
            index: RwLock::new(CatalogIndex::default()),
        };
        catalog.reload()?;
        Ok(catalog)
    }

    /// Strictly rescan `{data_dir}/snapshots` on disk and atomically replace
    /// the in-memory metadata index.
    pub fn reload(&self) -> Result<()> {
        let loaded = self.scan_disk_strict()?;
        *self.write_index() = loaded;
        Ok(())
    }

    /// Start a new snapshot for `vm_id`.
    ///
    /// Creates the staging directory; the snapshot enters the catalog only on
    /// [`PendingSnapshot::commit`].
    pub fn begin(&self, vm_id: &str) -> Result<PendingSnapshot<'_>> {
        validate_snapshot_id(vm_id)?;
        reject_symlink(&self.root)?;
        reject_symlink(&self.vm_dir(vm_id))?;
        let pending = PendingSnapshot {
            catalog: self,
            vm_id: vm_id.to_owned(),
            id: Uuid::new_v4().to_string(),
            published: false,
        };
        std::fs::create_dir_all(pending.dir()).map_err(SnapshotError::from)?;
        secure_dir(&self.root)?;
        secure_dir(&self.vm_dir(vm_id))?;
        secure_dir(&pending.dir())?;
        sync_dir(&self.vm_dir(vm_id))?;
        sync_dir(&self.root)?;
        if let Some(data_dir) = self.root.parent() {
            sync_dir(data_dir)?;
        }
        Ok(pending)
    }

    /// List all snapshots for a VM, sorted by creation time (oldest first).
    pub fn list(&self, vm_id: &str) -> Result<Vec<SnapshotInfo>> {
        validate_snapshot_id(vm_id)?;
        self.sync_vm_dir(vm_id)?;
        let mut entries: Vec<SnapshotInfo> = self
            .read_index()
            .entries
            .values()
            .filter(|cached| cached.meta.vm_id == vm_id)
            .map(|cached| SnapshotInfo::from(&cached.meta))
            .collect();
        entries.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(entries)
    }

    /// Look up a single snapshot by ID from the stamp-coherent metadata index.
    pub fn get(&self, vm_id: &str, snapshot_id: &str) -> Result<SnapshotMeta> {
        validate_snapshot_id(vm_id)?;
        validate_snapshot_id(snapshot_id)?;
        let snap_dir = self.snapshot_dir(vm_id, snapshot_id);
        let meta_file = Self::meta_path(&snap_dir);

        let cached = self.read_index().entries.get(snapshot_id).cloned();
        if let Some(cached) = cached
            && cached.meta.vm_id == vm_id
        {
            match FileStamp::probe(&meta_file)? {
                Some(stamp) if stamp == cached.meta_stamp => {
                    reject_symlink(&cached.meta.vmstate_path)?;
                    return Ok(cached.meta);
                }
                Some(_) => match self.read_meta_stamped(vm_id, snapshot_id, &snap_dir) {
                    Ok(fresh) => {
                        let meta = fresh.meta.clone();
                        self.write_index()
                            .entries
                            .insert(snapshot_id.to_owned(), fresh);
                        return Ok(meta);
                    }
                    Err(err) => {
                        let mut index = self.write_index();
                        index.entries.remove(snapshot_id);
                        index.vm_stamps.remove(vm_id);
                        return Err(err);
                    }
                },
                None => {
                    let mut index = self.write_index();
                    if index
                        .entries
                        .get(snapshot_id)
                        .is_some_and(|c| c.meta.vm_id == vm_id)
                    {
                        index.entries.remove(snapshot_id);
                    }
                    index.vm_stamps.remove(vm_id);
                    return Err(SnapshotError::Snapshot(format!(
                        "snapshot {snapshot_id} not found for VM {vm_id}"
                    )));
                }
            }
        }

        reject_symlink(&self.root)?;
        reject_symlink(&self.vm_dir(vm_id))?;
        reject_symlink(&snap_dir)?;
        if !snap_dir.exists() {
            return Err(SnapshotError::Snapshot(format!(
                "snapshot {snapshot_id} not found for VM {vm_id}"
            )));
        }
        let fresh = self.read_meta_stamped(vm_id, snapshot_id, &snap_dir)?;
        let meta = fresh.meta.clone();
        self.write_index()
            .entries
            .insert(snapshot_id.to_owned(), fresh);
        Ok(meta)
    }

    /// Look up the newest snapshot carrying label `key == value` from the
    /// stamp-coherent metadata index.
    #[must_use]
    pub fn find_latest_by_label(&self, key: &str, value: &str) -> Option<SnapshotMeta> {
        let _ = self.sync_all();
        self.read_index()
            .entries
            .values()
            .map(|cached| &cached.meta)
            .filter(|meta| meta.labels.get(key).is_some_and(|v| v == value))
            .max_by(|a, b| {
                a.created_at
                    .cmp(&b.created_at)
                    .then_with(|| a.id.cmp(&b.id))
            })
            .cloned()
    }

    /// Look up a snapshot for restore, verifying its identifier and that its
    /// `vmstate_path` (and parent directory) still resolves strictly inside
    /// this catalog's root on disk.
    pub fn restore(&self, snapshot_id: &str) -> Result<SnapshotMeta> {
        validate_snapshot_id(snapshot_id)?;
        let meta = self.find_by_id(snapshot_id)?;
        self.validate_vmstate_path(&meta.vmstate_path)?;
        if let Some(ref mem_path) = meta.mem_path {
            let snap_dir = self.snapshot_dir(&meta.vm_id, &meta.id);
            validate_path_within_catalog_root(&self.root, Some(&snap_dir), mem_path, "mem_path")?;
        }
        Ok(meta)
    }

    /// Verify that `vmstate_path` and its parent snapshot directory resolve
    /// strictly within this catalog's root directory with no symlink or `..`
    /// traversal, returning the canonicalized snapshot directory.
    pub fn validate_vmstate_path(&self, vmstate_path: &Path) -> Result<PathBuf> {
        validate_path_within_catalog_root(&self.root, None, vmstate_path, "vmstate_path")
    }

    /// Delete a snapshot directory from disk and remove it from the in-memory
    /// metadata index.
    pub fn delete(&self, vm_id: &str, snapshot_id: &str) -> Result<()> {
        validate_snapshot_id(vm_id)?;
        validate_snapshot_id(snapshot_id)?;
        reject_symlink(&self.root)?;
        reject_symlink(&self.vm_dir(vm_id))?;
        let path = self.snapshot_dir(vm_id, snapshot_id);
        reject_symlink(&path)?;
        {
            let mut index = self.write_index();
            if !path.exists() {
                if index
                    .entries
                    .get(snapshot_id)
                    .is_some_and(|c| c.meta.vm_id == vm_id)
                {
                    index.entries.remove(snapshot_id);
                }
                index.vm_stamps.remove(vm_id);
                return Err(SnapshotError::Snapshot(format!(
                    "snapshot {snapshot_id} not found for VM {vm_id}"
                )));
            }
            std::fs::remove_dir_all(&path).map_err(SnapshotError::from)?;
            if index
                .entries
                .get(snapshot_id)
                .is_some_and(|c| c.meta.vm_id == vm_id)
            {
                index.entries.remove(snapshot_id);
            }
            index.vm_stamps.remove(vm_id);
            index.root_stamp = None;
        }
        sync_dir(&self.vm_dir(vm_id))?;
        info!(snapshot_id, vm_id, "snapshot deleted");
        Ok(())
    }

    /// Remove staging directories left behind by a crash mid-checkpoint.
    ///
    /// A committed snapshot is renamed into place atomically, so anything still
    /// staged when the process died is unfinished by definition — and can be
    /// holding a full memory dump.
    pub fn sweep_incomplete(&self) {
        if reject_symlink(&self.root).is_err() {
            return;
        }
        let Ok(vms) = std::fs::read_dir(&self.root) else {
            return;
        };
        for vm in vms.flatten() {
            if vm
                .file_type()
                .is_ok_and(|ft| ft.is_symlink() || !ft.is_dir())
            {
                continue;
            }
            let vm_name = vm.file_name().to_string_lossy().into_owned();
            if validate_snapshot_id(&vm_name).is_err() {
                continue;
            }
            let Ok(entries) = std::fs::read_dir(vm.path()) else {
                continue;
            };
            for entry in entries.flatten() {
                if entry
                    .file_type()
                    .is_ok_and(|ft| ft.is_symlink() || !ft.is_dir())
                {
                    continue;
                }
                let path = entry.path();
                let staged = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .and_then(|name| name.strip_prefix('.')?.strip_suffix(STAGING_SUFFIX))
                    .is_some_and(|id| validate_snapshot_id(id).is_ok());
                if staged {
                    match std::fs::remove_dir_all(&path) {
                        Ok(()) => info!(path = %path.display(), "removed incomplete snapshot"),
                        Err(e) => {
                            warn!(path = %path.display(), error = %e, "failed to remove incomplete snapshot");
                        }
                    }
                }
            }
        }
    }

    /// Find a snapshot by ID alone from the stamp-coherent metadata index,
    /// probing owner directories on disk only on cache miss.
    pub fn find_by_id(&self, snapshot_id: &str) -> Result<SnapshotMeta> {
        validate_snapshot_id(snapshot_id)?;
        let cached = self.read_index().entries.get(snapshot_id).cloned();
        if let Some(cached) = cached {
            let vm_id = &cached.meta.vm_id;
            let snap_dir = self.snapshot_dir(vm_id, snapshot_id);
            let meta_file = Self::meta_path(&snap_dir);
            match FileStamp::probe(&meta_file)? {
                Some(stamp) if stamp == cached.meta_stamp => {
                    reject_symlink(&cached.meta.vmstate_path)?;
                    return Ok(cached.meta);
                }
                Some(_) => match self.read_meta_stamped(vm_id, snapshot_id, &snap_dir) {
                    Ok(fresh) => {
                        let meta = fresh.meta.clone();
                        self.write_index()
                            .entries
                            .insert(snapshot_id.to_owned(), fresh);
                        return Ok(meta);
                    }
                    Err(err) => {
                        let mut index = self.write_index();
                        index.entries.remove(snapshot_id);
                        index.vm_stamps.remove(vm_id);
                        return Err(err);
                    }
                },
                None => {
                    let mut index = self.write_index();
                    if index
                        .entries
                        .get(snapshot_id)
                        .is_some_and(|c| c.meta.vm_id == *vm_id)
                    {
                        index.entries.remove(snapshot_id);
                    }
                    index.vm_stamps.remove(vm_id);
                }
            }
        }

        reject_symlink(&self.root)?;
        if !self.root.exists() {
            return Err(SnapshotError::Snapshot(format!(
                "snapshot {snapshot_id} not found"
            )));
        }
        for entry in std::fs::read_dir(&self.root).map_err(SnapshotError::from)? {
            let entry = entry.map_err(SnapshotError::from)?;
            let vm_path = entry.path();
            reject_symlink(&vm_path)?;
            if !vm_path.is_dir() {
                continue;
            }
            let vm_id = entry.file_name().to_string_lossy().into_owned();
            validate_snapshot_id(&vm_id)?;
            let snap_path = vm_path.join(snapshot_id);
            reject_symlink(&snap_path)?;
            if is_catalog_entry(&snap_path) {
                let fresh = self.read_meta_stamped(&vm_id, snapshot_id, &snap_path)?;
                let meta = fresh.meta.clone();
                self.write_index()
                    .entries
                    .insert(snapshot_id.to_owned(), fresh);
                return Ok(meta);
            }
        }
        Err(SnapshotError::Snapshot(format!(
            "snapshot {snapshot_id} not found"
        )))
    }

    /// List all snapshots across every owner directory from the stamp-coherent
    /// metadata index, sorted by creation time.
    pub fn list_all(&self) -> Result<Vec<SnapshotInfo>> {
        self.sync_all()?;
        let mut all: Vec<SnapshotInfo> = self
            .read_index()
            .entries
            .values()
            .map(|cached| SnapshotInfo::from(&cached.meta))
            .collect();
        all.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(all)
    }

    /// Rootfs images that catalogued snapshots depend on.
    ///
    /// Restore rebuilds the dm-snapshot origin from
    /// [`SnapshotMeta::rootfs_path`], and the guest memory in the snapshot was
    /// captured against those exact bytes — re-converting the same image with a
    /// different `vm-agent` produces a different file and is not a substitute.
    /// Anything that garbage-collects rootfs images must treat these as pinned.
    pub fn referenced_rootfs_paths(&self) -> Result<BTreeSet<PathBuf>> {
        reject_symlink(&self.root)?;
        if !self.root.exists() {
            return Ok(BTreeSet::new());
        }
        let mut pinned = BTreeSet::new();
        for vm in std::fs::read_dir(&self.root).map_err(SnapshotError::from)? {
            let vm = vm.map_err(SnapshotError::from)?;
            let vm_dir = vm.path();
            reject_symlink(&vm_dir)?;
            if !vm_dir.is_dir() {
                continue;
            }
            let vm_id = vm.file_name().to_string_lossy().into_owned();
            validate_snapshot_id(&vm_id)?;
            for snapshot in std::fs::read_dir(&vm_dir).map_err(SnapshotError::from)? {
                let snapshot = snapshot.map_err(SnapshotError::from)?;
                let snapshot_dir = snapshot.path();
                if !is_catalog_entry(&snapshot_dir) {
                    continue;
                }
                let snap_id = snapshot.file_name().to_string_lossy().into_owned();
                // Strict by design: a catalogued directory always carries a
                // readable record (see [`PendingSnapshot`]), so a failure here
                // is real corruption — and treating unknown references as "none"
                // is what would delete an image a restore still needs.
                if let Some(rootfs) = self.read_meta(&vm_id, &snap_id, &snapshot_dir)?.rootfs_path {
                    pinned.insert(PathBuf::from(rootfs));
                }
            }
        }
        Ok(pinned)
    }

    /// Delete a snapshot knowing only its ID (searches across all owner directories).
    pub fn delete_by_id(&self, snapshot_id: &str) -> Result<()> {
        validate_snapshot_id(snapshot_id)?;
        let meta = self.find_by_id(snapshot_id)?;
        self.delete(&meta.vm_id, snapshot_id)
    }

    fn read_index(&self) -> RwLockReadGuard<'_, CatalogIndex> {
        self.index.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write_index(&self) -> RwLockWriteGuard<'_, CatalogIndex> {
        self.index.write().unwrap_or_else(PoisonError::into_inner)
    }

    fn sync_vm_dir(&self, vm_id: &str) -> Result<()> {
        validate_snapshot_id(vm_id)?;
        reject_symlink(&self.root)?;
        let vm_dir = self.vm_dir(vm_id);
        let Some(vm_stamp) = FileStamp::probe(&vm_dir)? else {
            let mut index = self.write_index();
            index.vm_stamps.remove(vm_id);
            index.entries.retain(|_, c| c.meta.vm_id != vm_id);
            return Ok(());
        };

        let known_vm_stamp = self.read_index().vm_stamps.get(vm_id).copied();
        if known_vm_stamp == Some(vm_stamp) {
            let cached_for_vm: Vec<(String, FileStamp)> = self
                .read_index()
                .entries
                .iter()
                .filter(|(_, c)| c.meta.vm_id == vm_id)
                .map(|(id, c)| (id.clone(), c.meta_stamp))
                .collect();
            for (snap_id, expected_stamp) in cached_for_vm {
                let snap_dir = self.snapshot_dir(vm_id, &snap_id);
                let meta_file = Self::meta_path(&snap_dir);
                match FileStamp::probe(&meta_file)? {
                    Some(stamp) if stamp == expected_stamp => {}
                    Some(_) => match self.read_meta_stamped(vm_id, &snap_id, &snap_dir) {
                        Ok(fresh) => {
                            self.write_index().entries.insert(snap_id, fresh);
                        }
                        Err(err) => {
                            let mut index = self.write_index();
                            index.entries.remove(&snap_id);
                            index.vm_stamps.remove(vm_id);
                            return Err(err);
                        }
                    },
                    None => {
                        let mut index = self.write_index();
                        index.entries.remove(&snap_id);
                        index.vm_stamps.remove(vm_id);
                        return Err(SnapshotError::from(std::io::Error::new(
                            std::io::ErrorKind::NotFound,
                            format!("missing {}", meta_file.display()),
                        )));
                    }
                }
            }
            return Ok(());
        }

        let mut seen_ids = HashSet::new();
        let mut updates = Vec::new();
        for entry in std::fs::read_dir(&vm_dir).map_err(SnapshotError::from)? {
            let entry = entry.map_err(SnapshotError::from)?;
            let path = entry.path();
            reject_symlink(&path)?;
            if !is_catalog_entry(&path) {
                continue;
            }
            let snap_id = entry.file_name().to_string_lossy().into_owned();
            validate_snapshot_id(&snap_id)?;
            let meta_file = Self::meta_path(&path);
            let current_stamp = FileStamp::probe(&meta_file)?;
            let unchanged = self
                .read_index()
                .entries
                .get(&snap_id)
                .is_some_and(|c| c.meta.vm_id == vm_id && Some(c.meta_stamp) == current_stamp);
            if !unchanged {
                updates.push(self.read_meta_stamped(vm_id, &snap_id, &path)?);
            }
            seen_ids.insert(snap_id);
        }

        let mut index = self.write_index();
        index
            .entries
            .retain(|id, c| c.meta.vm_id != vm_id || seen_ids.contains(id));
        for fresh in updates {
            index.entries.insert(fresh.meta.id.clone(), fresh);
        }
        index.vm_stamps.insert(vm_id.to_owned(), vm_stamp);
        Ok(())
    }

    fn sync_all(&self) -> Result<()> {
        let Some(root_stamp) = FileStamp::probe(&self.root)? else {
            let mut index = self.write_index();
            index.entries.clear();
            index.vm_stamps.clear();
            index.root_stamp = None;
            return Ok(());
        };

        let known_root = self.read_index().root_stamp;
        let vm_ids: Vec<String> = if known_root == Some(root_stamp) {
            self.read_index().vm_stamps.keys().cloned().collect()
        } else {
            let mut live_vms = HashSet::new();
            for entry in std::fs::read_dir(&self.root).map_err(SnapshotError::from)? {
                let entry = entry.map_err(SnapshotError::from)?;
                let vm_path = entry.path();
                reject_symlink(&vm_path)?;
                if !vm_path.is_dir() {
                    continue;
                }
                let vm_id = entry.file_name().to_string_lossy().into_owned();
                validate_snapshot_id(&vm_id)?;
                live_vms.insert(vm_id);
            }
            {
                let mut index = self.write_index();
                index.vm_stamps.retain(|vm, _| live_vms.contains(vm));
                index
                    .entries
                    .retain(|_, c| live_vms.contains(&c.meta.vm_id));
            }
            live_vms.into_iter().collect()
        };

        for vm_id in &vm_ids {
            self.sync_vm_dir(vm_id)?;
        }
        if known_root != Some(root_stamp) {
            self.write_index().root_stamp = Some(root_stamp);
        }
        Ok(())
    }

    fn populate_index_best_effort(&self) {
        let root_stamp = match FileStamp::probe(&self.root) {
            Ok(Some(stamp)) => stamp,
            Ok(None) => return,
            Err(error) => {
                warn!(path = %self.root.display(), %error, "refusing symlinked snapshot catalog root");
                return;
            }
        };
        let Ok(vms) = std::fs::read_dir(&self.root) else {
            return;
        };
        let mut loaded = CatalogIndex::default();
        let mut all_clean = true;
        for vm in vms.flatten() {
            let vm_path = vm.path();
            let vm_stamp = match FileStamp::probe(&vm_path) {
                Ok(Some(stamp)) => stamp,
                Ok(None) => continue,
                Err(error) => {
                    warn!(path = %vm_path.display(), %error, "skipping symlinked VM directory in snapshot catalog");
                    all_clean = false;
                    continue;
                }
            };
            if !vm_path.is_dir() {
                continue;
            }
            let vm_id = vm.file_name().to_string_lossy().into_owned();
            if let Err(error) = validate_snapshot_id(&vm_id) {
                warn!(vm_id, %error, "skipping invalid VM directory name in snapshot catalog");
                all_clean = false;
                continue;
            }
            let Ok(entries) = std::fs::read_dir(&vm_path) else {
                all_clean = false;
                continue;
            };
            let mut vm_clean = true;
            for entry in entries.flatten() {
                let snap_dir = entry.path();
                if let Err(error) = reject_symlink(&snap_dir) {
                    warn!(path = %snap_dir.display(), %error, "skipping symlinked snapshot directory");
                    vm_clean = false;
                    continue;
                }
                if !is_catalog_entry(&snap_dir) {
                    continue;
                }
                let snap_id = entry.file_name().to_string_lossy().into_owned();
                match self.read_meta_stamped(&vm_id, &snap_id, &snap_dir) {
                    Ok(cached) => {
                        loaded.entries.insert(cached.meta.id.clone(), cached);
                    }
                    Err(error) => {
                        warn!(
                            vm_id,
                            snapshot_id = %snap_id,
                            %error,
                            "skipping corrupt or invalid snapshot record during catalog load"
                        );
                        vm_clean = false;
                    }
                }
            }
            if vm_clean {
                loaded.vm_stamps.insert(vm_id, vm_stamp);
            } else {
                all_clean = false;
            }
        }
        if all_clean {
            loaded.root_stamp = Some(root_stamp);
        }
        *self.write_index() = loaded;
    }

    fn scan_disk_strict(&self) -> Result<CatalogIndex> {
        let Some(root_stamp) = FileStamp::probe(&self.root)? else {
            return Ok(CatalogIndex::default());
        };
        let mut loaded = CatalogIndex {
            entries: HashMap::new(),
            root_stamp: Some(root_stamp),
            vm_stamps: HashMap::new(),
        };
        for vm in std::fs::read_dir(&self.root).map_err(SnapshotError::from)? {
            let vm = vm.map_err(SnapshotError::from)?;
            let vm_dir = vm.path();
            let Some(vm_stamp) = FileStamp::probe(&vm_dir)? else {
                continue;
            };
            if !vm_dir.is_dir() {
                continue;
            }
            let vm_id = vm.file_name().to_string_lossy().into_owned();
            validate_snapshot_id(&vm_id)?;
            for snapshot in std::fs::read_dir(&vm_dir).map_err(SnapshotError::from)? {
                let snapshot = snapshot.map_err(SnapshotError::from)?;
                let snap_dir = snapshot.path();
                reject_symlink(&snap_dir)?;
                if !is_catalog_entry(&snap_dir) {
                    continue;
                }
                let snap_id = snapshot.file_name().to_string_lossy().into_owned();
                let cached = self.read_meta_stamped(&vm_id, &snap_id, &snap_dir)?;
                loaded.entries.insert(cached.meta.id.clone(), cached);
            }
            loaded.vm_stamps.insert(vm_id, vm_stamp);
        }
        Ok(loaded)
    }

    fn vm_dir(&self, vm_id: &str) -> PathBuf {
        self.root.join(vm_id)
    }

    fn snapshot_dir(&self, vm_id: &str, snapshot_id: &str) -> PathBuf {
        self.vm_dir(vm_id).join(snapshot_id)
    }

    fn staging_dir(&self, vm_id: &str, snapshot_id: &str) -> PathBuf {
        self.vm_dir(vm_id)
            .join(format!(".{snapshot_id}{STAGING_SUFFIX}"))
    }

    fn meta_path(dir: &Path) -> PathBuf {
        dir.join("meta.json")
    }

    fn validate_meta(
        &self,
        expected_vm_id: &str,
        expected_snapshot_id: &str,
        dir: &Path,
        meta: &SnapshotMeta,
    ) -> Result<()> {
        validate_snapshot_id(expected_vm_id)?;
        validate_snapshot_id(expected_snapshot_id)?;
        validate_snapshot_id(&meta.vm_id)?;
        validate_snapshot_id(&meta.id)?;
        if meta.vm_id != expected_vm_id || meta.id != expected_snapshot_id {
            return Err(SnapshotError::config(format!(
                "snapshot metadata identity ({}/{}) does not match catalog path ({expected_vm_id}/{expected_snapshot_id})",
                meta.vm_id, meta.id
            )));
        }
        if let Some(ref parent_id) = meta.parent_id {
            validate_snapshot_id(parent_id)?;
        }
        validate_path_within_catalog_root(
            &self.root,
            Some(dir),
            &meta.vmstate_path,
            "vmstate_path",
        )?;
        if let Some(ref mem_path) = meta.mem_path {
            validate_path_within_catalog_root(&self.root, Some(dir), mem_path, "mem_path")?;
        }
        Ok(())
    }

    fn read_meta(&self, vm_id: &str, snapshot_id: &str, dir: &Path) -> Result<SnapshotMeta> {
        self.read_meta_stamped(vm_id, snapshot_id, dir)
            .map(|cached| cached.meta)
    }

    fn read_meta_stamped(
        &self,
        vm_id: &str,
        snapshot_id: &str,
        dir: &Path,
    ) -> Result<CachedSnapshot> {
        validate_snapshot_id(vm_id)?;
        validate_snapshot_id(snapshot_id)?;
        reject_symlink(&self.root)?;
        reject_symlink(&self.vm_dir(vm_id))?;
        reject_symlink(dir)?;
        let meta_file = Self::meta_path(dir);
        let meta_stamp = FileStamp::probe(&meta_file)?.ok_or_else(|| {
            SnapshotError::from(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("missing {}", meta_file.display()),
            ))
        })?;
        let json = std::fs::read_to_string(&meta_file).map_err(SnapshotError::from)?;
        let meta: SnapshotMeta = serde_json::from_str(&json)?;
        self.validate_meta(vm_id, snapshot_id, dir, &meta)?;
        Ok(CachedSnapshot { meta, meta_stamp })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Publish a snapshot the way a producer does: stage, write a `vmstate`,
    /// then commit.
    fn publish(catalog: &SnapshotCatalog, vm_id: &str, draft: SnapshotDraft) -> SnapshotMeta {
        let pending = catalog.begin(vm_id).unwrap();
        std::fs::write(pending.dir().join(VMSTATE_FILE), b"vmstate").unwrap();
        pending.commit(draft).unwrap()
    }

    fn draft() -> SnapshotDraft {
        SnapshotDraft {
            labels: HashMap::new(),
            name: None,
            snapshot_type: SnapshotType::Full,
            parent_id: None,
            kernel_path: None,
            rootfs_path: None,
            net_invariant: false,
            geometry: None,
            format: "fake/v1".into(),
        }
    }

    fn register_one(catalog: &SnapshotCatalog, vm_id: &str) -> SnapshotMeta {
        publish(catalog, vm_id, draft())
    }

    #[test]
    fn commit_publishes_atomically_and_records_catalog_paths() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = SnapshotCatalog::new(dir.path().to_str().unwrap());

        let pending = catalog.begin("vm-1").unwrap();
        let staging = pending.dir();
        let id = pending.id().to_owned();
        std::fs::write(staging.join(VMSTATE_FILE), b"vmstate").unwrap();
        std::fs::write(staging.join(MEM_FILE), b"mem").unwrap();
        // Nothing is catalogued while the snapshot is still being written.
        assert!(catalog.list("vm-1").unwrap().is_empty());

        let meta = pending.commit(draft()).unwrap();

        assert!(!staging.exists());
        let published = catalog.snapshot_dir("vm-1", &id);
        assert_eq!(meta.vmstate_path, published.join(VMSTATE_FILE));
        assert_eq!(meta.mem_path, Some(published.join(MEM_FILE)));
        assert_eq!(catalog.list("vm-1").unwrap().len(), 1);
        assert_eq!(
            std::fs::metadata(&published).unwrap().permissions().mode() & 0o777,
            0o700
        );
        for file in [VMSTATE_FILE, MEM_FILE, "meta.json"] {
            assert_eq!(
                std::fs::metadata(published.join(file))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }

    /// A host driver's image is neither `vmstate` nor `mem`: it commits all
    /// the same, every file private, and `image_files` names exactly it.
    #[test]
    fn commit_publishes_an_image_in_any_layout() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = SnapshotCatalog::new(dir.path().to_str().unwrap());
        let pending = catalog.begin("vm-1").unwrap();
        let staging = pending.dir();
        let id = pending.id().to_owned();
        std::fs::write(staging.join("vm.json"), b"{}").unwrap();
        std::fs::create_dir(staging.join("disks")).unwrap();
        std::fs::write(staging.join("disks/rootfs.img"), b"disk").unwrap();

        let meta = pending.commit(draft()).unwrap();

        let published = catalog.snapshot_dir("vm-1", &id);
        assert_eq!(meta.mem_path, None);
        let files = image_files(&published).unwrap();
        assert_eq!(
            files,
            [
                published.join("disks/rootfs.img"),
                published.join("vm.json")
            ]
        );
        for file in files {
            let mode = std::fs::metadata(file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn commit_refuses_an_empty_image() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = SnapshotCatalog::new(dir.path().to_str().unwrap());
        let pending = catalog.begin("vm-1").unwrap();
        assert!(pending.commit(draft()).is_err());
        assert!(catalog.list("vm-1").unwrap().is_empty());
    }

    #[test]
    fn commit_records_no_mem_when_the_snapshot_has_none() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = SnapshotCatalog::new(dir.path().to_str().unwrap());
        let meta = register_one(&catalog, "vm-1");
        assert_eq!(meta.mem_path, None);
    }

    #[test]
    fn labels_survive_the_catalog_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = SnapshotCatalog::new(dir.path().to_str().unwrap());

        let pending = catalog.begin("vm-1").unwrap();
        std::fs::write(pending.dir().join(VMSTATE_FILE), b"vmstate").unwrap();
        let labels = HashMap::from([("env".to_owned(), "prod".to_owned())]);
        pending
            .commit(SnapshotDraft {
                labels: labels.clone(),
                ..draft()
            })
            .unwrap();

        // Read back through the catalog (i.e. off disk), not from the meta
        // the commit returned — labels are only useful if they persist.
        let listed = catalog.list("vm-1").unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].labels, labels);
    }

    #[test]
    fn snapshots_catalogued_before_labels_existed_still_load() {
        let dir = tempfile::tempdir().unwrap();
        let snap_dir = dir.path().join("snapshots").join("vm-1").join("old-snap");
        std::fs::create_dir_all(&snap_dir).unwrap();
        let vmstate_path = snap_dir.join("vmstate");
        std::fs::write(&vmstate_path, b"vmstate").unwrap();
        // A meta.json written before the labels, net_invariant, and format fields existed.
        std::fs::write(
            SnapshotCatalog::meta_path(&snap_dir),
            serde_json::json!({
                "id": "old-snap",
                "vm_id": "vm-1",
                "name": null,
                "snapshot_type": "Full",
                "vmstate_path": vmstate_path,
                "mem_path": null,
                "created_at": "2026-01-01T00:00:00Z",
                "parent_id": null,
                "kernel_path": null,
                "rootfs_path": null
            })
            .to_string(),
        )
        .unwrap();

        let catalog = SnapshotCatalog::new(dir.path().to_str().unwrap());
        let listed = catalog.list("vm-1").unwrap();
        assert_eq!(listed.len(), 1, "pre-labels snapshot must still load");
        assert!(listed[0].labels.is_empty());
        let meta = catalog.get("vm-1", "old-snap").unwrap();
        // Field absent on disk -> legacy addressing -> the reconfig-RPC restore
        // path must stay selected.
        assert!(!meta.net_invariant);
        // Field absent on disk -> written by the only VMM there was.
        assert_eq!(meta.format, LEGACY_FORMAT);
    }

    #[test]
    fn format_survives_the_catalog_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = SnapshotCatalog::new(dir.path().to_str().unwrap());
        let meta = publish(
            &catalog,
            "vm-1",
            SnapshotDraft {
                format: "cloud-hypervisor/v3".into(),
                ..draft()
            },
        );
        assert_eq!(
            catalog.get("vm-1", &meta.id).unwrap().format,
            "cloud-hypervisor/v3"
        );
    }

    #[test]
    fn net_invariant_survives_the_catalog_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = SnapshotCatalog::new(dir.path().to_str().unwrap());
        let meta = publish(
            &catalog,
            "vm-1",
            SnapshotDraft {
                net_invariant: true,
                ..draft()
            },
        );
        assert!(catalog.get("vm-1", &meta.id).unwrap().net_invariant);
    }

    #[test]
    fn dropping_without_commit_leaves_no_trace() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = SnapshotCatalog::new(dir.path().to_str().unwrap());

        let staging = {
            let pending = catalog.begin("vm-1").unwrap();
            let staging = pending.dir();
            // A failed checkpoint can leave a partial memory dump behind.
            std::fs::write(staging.join(MEM_FILE), b"partial").unwrap();
            staging
        };

        assert!(!staging.exists());
        assert!(catalog.list("vm-1").unwrap().is_empty());
        // No record-less directory to trip readers up.
        assert!(catalog.referenced_rootfs_paths().unwrap().is_empty());
    }

    #[test]
    fn sweep_incomplete_reclaims_staging_left_by_a_crash() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = SnapshotCatalog::new(dir.path().to_str().unwrap());
        let kept = register_one(&catalog, "vm-1");

        // Simulate a process death between `begin` and `commit`: the staging
        // directory survives because `Drop` never ran.
        let orphan = catalog.staging_dir("vm-1", "22222222-dead-beef");
        std::fs::create_dir_all(&orphan).unwrap();
        std::fs::write(orphan.join(MEM_FILE), b"partial").unwrap();

        catalog.sweep_incomplete();

        assert!(!orphan.exists());
        assert!(catalog.get("vm-1", &kept.id).is_ok());
    }

    #[test]
    fn referenced_rootfs_paths_spans_every_vm_and_skips_snapshots_without_one() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = SnapshotCatalog::new(dir.path().to_str().unwrap());
        assert!(catalog.referenced_rootfs_paths().unwrap().is_empty());

        let with_rootfs = |vm_id: &str, rootfs: Option<String>| {
            publish(
                &catalog,
                vm_id,
                SnapshotDraft {
                    rootfs_path: rootfs,
                    ..draft()
                },
            )
        };
        with_rootfs("vm-1", Some("/var/lib/arcbox/sandbox/rootfs-a.ext4".into()));
        with_rootfs("vm-2", Some("/var/lib/arcbox/sandbox/rootfs-b.ext4".into()));
        with_rootfs("vm-2", None);

        assert_eq!(
            catalog.referenced_rootfs_paths().unwrap(),
            BTreeSet::from([
                PathBuf::from("/var/lib/arcbox/sandbox/rootfs-a.ext4"),
                PathBuf::from("/var/lib/arcbox/sandbox/rootfs-b.ext4"),
            ])
        );
    }

    #[test]
    fn referenced_rootfs_paths_fails_on_an_unreadable_record() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = SnapshotCatalog::new(dir.path().to_str().unwrap());
        let meta = register_one(&catalog, "vm-1");
        std::fs::write(
            SnapshotCatalog::meta_path(&catalog.snapshot_dir("vm-1", &meta.id)),
            "{ truncated",
        )
        .unwrap();
        // Guessing "no references" here would delete an image a restore needs.
        assert!(catalog.referenced_rootfs_paths().is_err());
    }

    #[test]
    fn test_list_empty() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = SnapshotCatalog::new(dir.path().to_str().unwrap());
        assert!(catalog.list("vm-1").unwrap().is_empty());
        assert!(catalog.list_all().unwrap().is_empty());
    }

    #[test]
    fn test_register_and_list() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = SnapshotCatalog::new(dir.path().to_str().unwrap());
        let meta = register_one(&catalog, "vm-1");
        let snapshots = catalog.list("vm-1").unwrap();
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].id, meta.id);
        assert_eq!(snapshots[0].vm_id, "vm-1");
    }

    #[test]
    fn test_register_and_get() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = SnapshotCatalog::new(dir.path().to_str().unwrap());
        let meta = publish(
            &catalog,
            "vm-2",
            SnapshotDraft {
                name: Some("my-snap".into()),
                snapshot_type: SnapshotType::Diff,
                ..draft()
            },
        );
        let loaded = catalog.get("vm-2", &meta.id).unwrap();
        assert_eq!(loaded.id, meta.id);
        assert_eq!(loaded.snapshot_type, SnapshotType::Diff);
        assert_eq!(loaded.name.as_deref(), Some("my-snap"));
    }

    #[test]
    fn test_delete_removes_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = SnapshotCatalog::new(dir.path().to_str().unwrap());
        let meta = register_one(&catalog, "vm-1");
        catalog.delete("vm-1", &meta.id).unwrap();
        assert!(catalog.list("vm-1").unwrap().is_empty());
    }

    #[test]
    fn test_find_by_id_across_vms() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = SnapshotCatalog::new(dir.path().to_str().unwrap());
        let meta = register_one(&catalog, "vm-42");
        let found = catalog.find_by_id(&meta.id).unwrap();
        assert_eq!(found.vm_id, "vm-42");
    }

    #[test]
    fn test_list_all_across_multiple_vms() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = SnapshotCatalog::new(dir.path().to_str().unwrap());
        register_one(&catalog, "vm-a");
        register_one(&catalog, "vm-a");
        register_one(&catalog, "vm-b");
        let all = catalog.list_all().unwrap();
        assert_eq!(all.len(), 3);
    }

    #[test]
    fn test_delete_by_id() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = SnapshotCatalog::new(dir.path().to_str().unwrap());
        let meta = register_one(&catalog, "vm-1");
        catalog.delete_by_id(&meta.id).unwrap();
        assert_eq!(catalog.list_all().unwrap().len(), 0);
    }

    #[test]
    fn all_catalog_entry_points_reject_traversal_and_illegal_ids() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = SnapshotCatalog::new(dir.path().to_str().unwrap());
        let valid = register_one(&catalog, "vm-1");

        for bad in [
            "",
            ".",
            "..",
            "../outside",
            "a/b",
            "a\\b",
            ".bad.partial",
            "bad id",
        ] {
            assert!(catalog.begin(bad).is_err(), "begin accepted {bad:?}");
            assert!(catalog.list(bad).is_err(), "list accepted {bad:?}");
            assert!(
                catalog.get(bad, &valid.id).is_err(),
                "get vm_id accepted {bad:?}"
            );
            assert!(
                catalog.get("vm-1", bad).is_err(),
                "get snapshot_id accepted {bad:?}"
            );
            assert!(
                catalog.delete(bad, &valid.id).is_err(),
                "delete vm_id accepted {bad:?}"
            );
            assert!(
                catalog.delete("vm-1", bad).is_err(),
                "delete snapshot_id accepted {bad:?}"
            );
            assert!(
                catalog.find_by_id(bad).is_err(),
                "find_by_id accepted {bad:?}"
            );
            assert!(
                catalog.delete_by_id(bad).is_err(),
                "delete_by_id accepted {bad:?}"
            );
            assert!(catalog.restore(bad).is_err(), "restore accepted {bad:?}");
        }
        // Valid snapshot remains untouched.
        assert_eq!(catalog.restore(&valid.id).unwrap().id, valid.id);
    }

    #[test]
    fn rejects_meta_with_vmstate_outside_catalog_root_or_mismatched_identity() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().to_str().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_vmstate = outside.path().join("vmstate");
        std::fs::write(&outside_vmstate, b"secret").unwrap();

        let catalog = SnapshotCatalog::new(data_dir);
        let meta = register_one(&catalog, "vm-1");
        let snap_dir = catalog.snapshot_dir("vm-1", &meta.id);
        let meta_file = SnapshotCatalog::meta_path(&snap_dir);

        // 1. vmstate_path pointing outside catalog root.
        let mut tampered = meta.clone();
        tampered.vmstate_path.clone_from(&outside_vmstate);
        std::fs::write(&meta_file, serde_json::to_vec(&tampered).unwrap()).unwrap();
        assert!(catalog.validate_vmstate_path(&outside_vmstate).is_err());
        assert!(catalog.reload().is_err());
        assert!(SnapshotCatalog::try_new(data_dir).is_err());
        assert!(catalog.referenced_rootfs_paths().is_err());
        let fresh = SnapshotCatalog::new(data_dir);
        assert!(fresh.get("vm-1", &meta.id).is_err());
        assert!(fresh.find_by_id(&meta.id).is_err());
        assert!(fresh.restore(&meta.id).is_err());

        // 2. Relative '..' traversal embedded in vmstate_path.
        let mut rel_tampered = meta.clone();
        rel_tampered.vmstate_path = snap_dir.join("..").join("..").join("vmstate");
        std::fs::write(&meta_file, serde_json::to_vec(&rel_tampered).unwrap()).unwrap();
        assert!(catalog.reload().is_err());
        assert!(
            SnapshotCatalog::new(data_dir)
                .get("vm-1", &meta.id)
                .is_err()
        );

        // 3. Mismatched snapshot id inside meta.json.
        let mut id_tampered = meta.clone();
        id_tampered.id = "wrong-id".into();
        std::fs::write(&meta_file, serde_json::to_vec(&id_tampered).unwrap()).unwrap();
        assert!(catalog.reload().is_err());
        assert!(
            SnapshotCatalog::new(data_dir)
                .get("vm-1", &meta.id)
                .is_err()
        );

        // 4. mem_path pointing outside catalog root.
        let mut mem_tampered = meta;
        mem_tampered.mem_path = Some(outside.path().join("mem"));
        std::fs::write(&meta_file, serde_json::to_vec(&mem_tampered).unwrap()).unwrap();
        assert!(catalog.reload().is_err());
        assert!(
            SnapshotCatalog::new(data_dir)
                .get("vm-1", &mem_tampered.id)
                .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_escape_on_snapshot_dir_and_files() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().to_str().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret");
        std::fs::write(&secret, b"keep-safe").unwrap();

        let catalog = SnapshotCatalog::new(data_dir);
        let valid = register_one(&catalog, "vm-1");

        // 1. Symlinked snapshot directory pointing outside catalog root.
        let sym_snap = catalog.snapshot_dir("vm-1", "symlink-snap");
        symlink(outside.path(), &sym_snap).unwrap();
        assert!(catalog.get("vm-1", "symlink-snap").is_err());
        assert!(catalog.find_by_id("symlink-snap").is_err());
        assert!(catalog.reload().is_err());
        assert!(catalog.delete("vm-1", "symlink-snap").is_err());
        assert!(
            secret.exists(),
            "delete must never traverse a symlinked snapshot dir"
        );
        std::fs::remove_file(&sym_snap).unwrap();

        // 2. Symlinked vmstate file inside a real snapshot directory.
        let snap_dir = catalog.snapshot_dir("vm-1", &valid.id);
        let vmstate = snap_dir.join(VMSTATE_FILE);
        std::fs::remove_file(&vmstate).unwrap();
        symlink(&secret, &vmstate).unwrap();
        assert!(catalog.validate_vmstate_path(&vmstate).is_err());
        assert!(catalog.restore(&valid.id).is_err());
        assert!(catalog.reload().is_err());
        assert!(
            SnapshotCatalog::new(data_dir)
                .get("vm-1", &valid.id)
                .is_err()
        );
        assert!(image_files(&snap_dir).is_err());
    }

    #[test]
    fn in_memory_index_stays_coherent_across_instances_and_in_place_mutations() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().to_str().unwrap();
        let catalog_a = SnapshotCatalog::new(data_dir);
        let catalog_b = SnapshotCatalog::new(data_dir);

        // Commit via catalog_b: catalog_a discovers and caches on get, find_by_id,
        // list, list_all, and find_latest_by_label without needing reconstruction.
        let warm_a = publish(
            &catalog_b,
            "vm-1",
            SnapshotDraft {
                name: Some("initial".into()),
                labels: HashMap::from([("arcbox.warm_key".into(), "key-1".into())]),
                ..draft()
            },
        );
        assert_eq!(catalog_a.find_by_id(&warm_a.id).unwrap().vm_id, "vm-1");
        assert_eq!(
            catalog_a.get("vm-1", &warm_a.id).unwrap().name.as_deref(),
            Some("initial")
        );
        assert_eq!(catalog_a.list("vm-1").unwrap().len(), 1);
        assert_eq!(
            catalog_a
                .find_latest_by_label("arcbox.warm_key", "key-1")
                .unwrap()
                .id,
            warm_a.id
        );

        let warm_b = publish(
            &catalog_b,
            "vm-2",
            SnapshotDraft {
                labels: HashMap::from([("arcbox.warm_key".into(), "key-2".into())]),
                ..draft()
            },
        );
        assert_eq!(catalog_a.list_all().unwrap().len(), 2);

        // Overwrite meta.json in place on disk: stamp change triggers re-read.
        let meta_a_path = SnapshotCatalog::meta_path(&catalog_a.snapshot_dir("vm-1", &warm_a.id));
        let mut updated = warm_a.clone();
        updated.name = Some("mutated-on-disk".into());
        std::fs::write(&meta_a_path, serde_json::to_vec(&updated).unwrap()).unwrap();
        assert_eq!(
            catalog_a.find_by_id(&warm_a.id).unwrap().name.as_deref(),
            Some("mutated-on-disk")
        );
        assert_eq!(
            catalog_a.get("vm-1", &warm_a.id).unwrap().name.as_deref(),
            Some("mutated-on-disk")
        );

        // Delete via catalog_b: catalog_a evicts stale cache entry on lookup/list.
        catalog_b.delete("vm-1", &warm_a.id).unwrap();
        assert!(catalog_a.get("vm-1", &warm_a.id).is_err());
        assert!(catalog_a.find_by_id(&warm_a.id).is_err());
        assert_eq!(catalog_a.list("vm-1").unwrap().len(), 0);
        assert_eq!(catalog_a.list_all().unwrap().len(), 1);

        catalog_b.delete_by_id(&warm_b.id).unwrap();
        assert!(catalog_a.find_by_id(&warm_b.id).is_err());
        assert_eq!(catalog_a.list_all().unwrap().len(), 0);
    }
}
