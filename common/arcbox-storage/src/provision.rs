use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};

use uuid::Uuid;

use crate::probe::write_provision_header;
use crate::{
    Error, ImageIdentity, Result, StorageLayout, StorageManifest, VolumeRecord, VolumeRole,
    VolumeState, filesystem_uuid, manifest_path,
};

#[cfg(test)]
mod tests;

/// Verifies the manifest and the exact image pair without provisioning files.
///
/// If the host volume's `st_dev` changed across a remount while both regular
/// images kept their recorded inodes on the same host device and match their
/// recorded filesystem identities, this atomically updates the manifest's
/// `device` fields under the storage lock and returns the healed manifest.
///
/// # Errors
/// Returns an error if the paths, file identities, or filesystems do not match.
pub fn verify_pair(data: &Path, metadata: &Path) -> Result<StorageManifest> {
    let (manifest, directory) = load_pair(data, metadata)?;
    if manifest.check_images_for_drift(directory)?.is_some()
        && let Some(healed) = heal_persisted_manifest(directory, &manifest, true)?
    {
        return Ok(healed);
    }
    Ok(manifest)
}

/// Verifies the manifest paths and both filesystems, but not the host file
/// identities that a copy or restore of the pair changes.
///
/// Recovery accepts such a pair before its offline check; only
/// [`rebind_pair`] records the new identities, after that check passes.
///
/// # Errors
/// Returns an error if the paths or filesystems do not match.
pub fn verify_pair_filesystems(data: &Path, metadata: &Path) -> Result<StorageManifest> {
    let (manifest, directory) = load_pair(data, metadata)?;
    manifest.verify_filesystems(directory)?;
    Ok(manifest)
}

/// Binds the manifest to the pair's current host file identities.
///
/// A copy, a move across volumes, or a restore from backup gives both images
/// new inodes while their filesystems stay the same. The caller must stop the
/// VM, preserve and check the pair, and save the replaced manifest bytes
/// before this operation. Both filesystem UUIDs must still match; nothing
/// else in the manifest changes.
///
/// # Errors
/// Returns an error if the paths or filesystems do not match, or the rebound
/// manifest cannot be saved.
pub fn rebind_pair(data: &Path, metadata: &Path) -> Result<StorageManifest> {
    let path = manifest_path(data);
    if !path.try_exists()? {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("{} does not exist", path.display()),
        )
        .into());
    }
    let _lock = lock_manifest(data)?;
    let (manifest, directory) = load_pair(data, metadata)?;
    let rebound = manifest.rebind_images(directory)?;
    if rebound != manifest {
        rebound.save(&path)?;
    }
    Ok(rebound)
}

fn load_pair<'a>(data: &'a Path, metadata: &Path) -> Result<(StorageManifest, &'a Path)> {
    let manifest = StorageManifest::load(&manifest_path(data))?;
    let directory = data
        .parent()
        .ok_or_else(|| Error::RecoveryRequired("data image has no parent".into()))?;
    if metadata.parent() != Some(directory)
        || manifest.data.filename != filename(data)?
        || manifest.metadata.filename != filename(metadata)?
    {
        return Err(Error::RecoveryRequired(
            "image paths do not match the storage manifest".into(),
        ));
    }
    Ok((manifest, directory))
}

/// Provisions a new pair or adopts recognized existing filesystems.
///
/// An existing manifest is authoritative: a missing member is never recreated.
/// A legacy Btrfs-only image is admitted provisionally; the guest must verify
/// original metadata before it consumes the metadata image's format authority.
///
/// # Errors
/// Returns an error for incomplete pairs, unknown filesystems, or I/O failures.
pub fn prepare_pair(
    data: &Path,
    metadata: &Path,
    data_size: u64,
    metadata_size: u64,
) -> Result<StorageManifest> {
    let path = manifest_path(data);
    let directory = data
        .parent()
        .ok_or_else(|| Error::RecoveryRequired("data image has no parent".into()))?;
    if metadata.parent() != Some(directory) {
        return Err(Error::RecoveryRequired(
            "paired images must share a directory".into(),
        ));
    }
    fs::create_dir_all(directory)?;
    let _lock = lock_manifest(data)?;
    match fs::read(&path) {
        Ok(bytes) => {
            let mut manifest: StorageManifest = serde_json::from_slice(&bytes)?;
            manifest.validate()?;
            if manifest.data.filename != filename(data)?
                || manifest.metadata.filename != filename(metadata)?
            {
                return Err(Error::RecoveryRequired(
                    "image paths do not match the storage manifest".into(),
                ));
            }
            publish_images(&mut manifest, &path, directory)?;
            grow_image(data, data_size)?;
            grow_image(metadata, metadata_size)?;
            return Ok(manifest);
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }

    let data_exists = data.try_exists()?;
    let metadata_exists = metadata.try_exists()?;
    let mut staged = Vec::new();
    let prepared = (|| {
        let (data_record, metadata_record, layout) = match (data_exists, metadata_exists) {
            (false, false) => (
                create_image(data, data_size, &mut staged)?,
                create_image(metadata, metadata_size, &mut staged)?,
                StorageLayout::Fresh,
            ),
            (true, true) => (
                adopt_image(data, VolumeRole::Data)?,
                adopt_image(metadata, VolumeRole::Metadata)?,
                StorageLayout::LegacyPair,
            ),
            (true, false) => (
                adopt_image(data, VolumeRole::Data)?,
                create_image(metadata, metadata_size, &mut staged)?,
                StorageLayout::LegacyMigration,
            ),
            (false, true) => {
                return Err(Error::RecoveryRequired(
                    "data image is missing while its metadata image exists".into(),
                ));
            }
        };
        let manifest = StorageManifest {
            version: 1,
            data: data_record,
            metadata: metadata_record,
            layout,
        };
        manifest.save(&path)?;
        Ok(manifest)
    })();
    let mut manifest = match prepared {
        Ok(manifest) => manifest,
        // The manifest may survive a crash. Its staged images must survive too.
        Err(
            error @ Error::Atomic(arcbox_atomic_file::AtomicWriteError::DurabilityUncertain {
                ..
            }),
        ) => return Err(error),
        Err(error) => {
            for path in staged {
                fs::remove_file(&path).map_err(|cleanup| {
                    Error::RecoveryRequired(format!(
                        "{error}; remove staged image {}: {cleanup}",
                        path.display()
                    ))
                })?;
            }
            return Err(error);
        }
    };
    publish_images(&mut manifest, &path, directory)?;
    grow_image(data, data_size)?;
    grow_image(metadata, metadata_size)?;
    Ok(manifest)
}

fn lock_manifest(data: &Path) -> Result<File> {
    // Keep a stable lock inode so concurrent initializers and verifiers cannot
    // race manifest updates.
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(data.with_extension("storage.lock"))?;
    lock.lock()?;
    Ok(lock)
}

pub fn heal_persisted_manifest(
    directory: &Path,
    expected: &StorageManifest,
    require_manifest: bool,
) -> Result<Option<StorageManifest>> {
    let data_path = directory.join(&expected.data.filename);
    let path = manifest_path(&data_path);
    if !require_manifest && !path.try_exists()? {
        return Ok(None);
    }
    let _lock = lock_manifest(&data_path)?;
    let mut current = match fs::read(&path) {
        Ok(bytes) => {
            let manifest: StorageManifest = serde_json::from_slice(&bytes)?;
            manifest.validate()?;
            manifest
        }
        Err(error) if !require_manifest && error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    };
    if current.data.filename != expected.data.filename
        || current.metadata.filename != expected.metadata.filename
    {
        return Err(Error::RecoveryRequired(
            "image paths do not match the storage manifest".into(),
        ));
    }
    if current.data.filesystem_uuid != expected.data.filesystem_uuid
        || current.metadata.filesystem_uuid != expected.metadata.filesystem_uuid
        || current.data.image.inode != expected.data.image.inode
        || current.metadata.image.inode != expected.metadata.image.inode
    {
        return Err(Error::RecoveryRequired(
            "persisted storage manifest belongs to a different volume pair".into(),
        ));
    }
    if let Some(actual_device) = current.check_images_for_drift(directory)? {
        current.data.image.device = actual_device;
        current.metadata.image.device = actual_device;
        current.save(&path)?;
    }
    Ok(Some(current))
}

fn grow_image(path: &Path, size: u64) -> Result<()> {
    let file = OpenOptions::new().write(true).open(path)?;
    if file.metadata()?.len() < size {
        file.set_len(size)?;
        file.sync_all()?;
    }
    Ok(())
}

fn filename(path: &Path) -> Result<String> {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned)
        .ok_or_else(|| {
            Error::RecoveryRequired(format!("invalid image filename {}", path.display()))
        })
}

fn staging_path(directory: &Path, uuid: Uuid) -> PathBuf {
    directory.join(format!(".arcbox-volume-{uuid}.pending"))
}

struct PublishSource {
    role: VolumeRole,
    destination: PathBuf,
    staged_to_link: Option<PathBuf>,
    identity: ImageIdentity,
}

fn publish_images(
    manifest: &mut StorageManifest,
    manifest_file: &Path,
    directory: &Path,
) -> Result<()> {
    let mut sources = Vec::with_capacity(2);
    for role in [VolumeRole::Data, VolumeRole::Metadata] {
        let record = manifest.volume(role);
        let destination = directory.join(&record.filename);
        match ImageIdentity::read(&destination) {
            Ok(identity) => {
                if identity.inode != record.image.inode {
                    return Err(Error::RecoveryRequired(format!(
                        "{} was replaced; restore the paired images",
                        destination.display()
                    )));
                }
                manifest.verify_volume(role, &destination)?;
                sources.push(PublishSource {
                    role,
                    destination,
                    staged_to_link: None,
                    identity,
                });
            }
            Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                let staged = staging_path(directory, record.filesystem_uuid);
                if record.state != VolumeState::New {
                    return Err(Error::RecoveryRequired(format!(
                        "{} has no authorized staged image",
                        destination.display()
                    )));
                }
                let identity = ImageIdentity::read(&staged)?;
                if identity.inode != record.image.inode {
                    return Err(Error::RecoveryRequired(format!(
                        "{} has no authorized staged image",
                        destination.display()
                    )));
                }
                manifest.verify_volume(role, &staged)?;
                sources.push(PublishSource {
                    role,
                    destination,
                    staged_to_link: Some(staged),
                    identity,
                });
            }
            Err(error) => return Err(error),
        }
    }

    let data_device = sources[0].identity.device;
    let metadata_device = sources[1].identity.device;
    let exact_device = data_device == manifest.data.image.device
        && metadata_device == manifest.metadata.image.device;
    let drifted_device = !exact_device
        && manifest.data.image.device == manifest.metadata.image.device
        && data_device == metadata_device;
    if !exact_device && !drifted_device {
        for source in &sources {
            if source.identity.device != manifest.volume(source.role).image.device {
                return if source.staged_to_link.is_some() {
                    Err(Error::RecoveryRequired(format!(
                        "{} has no authorized staged image",
                        source.destination.display()
                    )))
                } else {
                    Err(Error::RecoveryRequired(format!(
                        "{} was replaced; restore the paired images",
                        source.destination.display()
                    )))
                };
            }
        }
    }

    // Validate any remaining staged files before persisting a device-drift heal
    // so a tampered staging path never mutates the manifest on disk.
    let mut staged_to_remove = Vec::with_capacity(2);
    for (record, source) in [&manifest.data, &manifest.metadata]
        .into_iter()
        .zip(&sources)
    {
        let staged = staging_path(directory, record.filesystem_uuid);
        match ImageIdentity::read(&staged) {
            Ok(identity)
                if identity.inode == record.image.inode
                    && identity.device == source.identity.device =>
            {
                staged_to_remove.push(staged);
            }
            Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {}
            Ok(_) => {
                return Err(Error::RecoveryRequired(format!(
                    "staged image {} was replaced",
                    staged.display()
                )));
            }
            Err(error) => return Err(error),
        }
    }

    if drifted_device {
        manifest.data.image.device = data_device;
        manifest.metadata.image.device = metadata_device;
        manifest.save(manifest_file)?;
    }

    for source in &sources {
        if let Some(staged) = &source.staged_to_link {
            // Linking cannot overwrite a foreign destination and retains the recorded inode.
            fs::hard_link(staged, &source.destination)?;
        }
    }
    let directory_file = File::open(directory)?;
    directory_file.sync_all()?;
    for staged in staged_to_remove {
        fs::remove_file(staged)?;
    }
    directory_file.sync_all()?;
    Ok(())
}

fn create_image(path: &Path, size: u64, staged: &mut Vec<PathBuf>) -> Result<VolumeRecord> {
    let uuid = Uuid::new_v4();
    let directory = path
        .parent()
        .ok_or_else(|| Error::RecoveryRequired("image has no parent".into()))?;
    let temporary = staging_path(directory, uuid);
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    staged.push(temporary.clone());
    file.set_len(size)?;
    write_provision_header(&mut file, uuid)?;
    File::open(directory)?.sync_all()?;
    Ok(VolumeRecord {
        filename: filename(path)?,
        image: ImageIdentity::read(&temporary)?,
        filesystem_uuid: uuid,
        state: VolumeState::New,
    })
}

fn adopt_image(path: &Path, role: VolumeRole) -> Result<VolumeRecord> {
    let uuid = filesystem_uuid(path, role)?
        .filter(|uuid| !uuid.is_nil())
        .ok_or_else(|| {
            Error::RecoveryRequired(format!(
                "{} has no recognized {role:?} filesystem; an existing image cannot be initialized",
                path.display()
            ))
        })?;
    Ok(VolumeRecord {
        filename: filename(path)?,
        image: ImageIdentity::read(path)?,
        filesystem_uuid: uuid,
        state: VolumeState::Ready,
    })
}
