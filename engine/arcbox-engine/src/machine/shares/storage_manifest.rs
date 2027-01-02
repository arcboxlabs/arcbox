//! Storage manifest migration and host/guest synchronization (`V-02`).

use std::fs;
use std::path::Path;
use std::sync::PoisonError;

use arcbox_constants::paths::{host, share_system_dir};
use arcbox_storage::{StorageLayout, StorageManifest, VolumeState};

use super::staging::{SHARE_STAGING_LOCK, move_or_copy_file, stage_regular_copy};
use crate::error::Result;

const STORAGE_MANIFEST_SUFFIX: &str = ".storage.json";

/// Migrates legacy `<data_dir>/storage/*.storage.json` into
/// `<data_dir>/share/system/storage/` and reconciles guest formatting progress
/// back into `<data_dir>/data/*.storage.json`.
pub fn reconcile_system_storage_manifests_to_host(data_dir: &Path) -> Result<()> {
    let _guard = SHARE_STAGING_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    reconcile_system_storage_manifests_to_host_unlocked(data_dir)
}

fn reconcile_system_storage_manifests_to_host_unlocked(data_dir: &Path) -> Result<()> {
    let share_storage = share_system_dir(data_dir).join("storage");
    migrate_legacy_storage_dir(data_dir, &share_storage)?;

    let Ok(entries) = fs::read_dir(&share_storage) else {
        return Ok(());
    };
    let host_data_dir = data_dir.join(host::DATA);
    for entry in entries {
        let entry = entry?;
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let Some(stem) = name.strip_suffix(STORAGE_MANIFEST_SUFFIX) else {
            continue;
        };
        let share_manifest_path = entry.path();
        if !share_manifest_path.is_file() {
            continue;
        }
        let Ok(guest_manifest) = StorageManifest::load(&share_manifest_path) else {
            continue;
        };
        let host_manifest_path = host_data_dir.join(name);
        if !host_manifest_path.exists() {
            if host_data_dir.join(format!("{stem}.img")).is_file() {
                fs::create_dir_all(&host_data_dir)?;
                let _ = guest_manifest.save(&host_manifest_path);
            }
            continue;
        }
        let Ok(mut host_manifest) = StorageManifest::load(&host_manifest_path) else {
            continue;
        };
        if guest_manifest_advances(&host_manifest, &guest_manifest) {
            host_manifest.data.state = guest_manifest.data.state;
            host_manifest.metadata.state = guest_manifest.metadata.state;
            host_manifest.layout = guest_manifest.layout;
            host_manifest
                .save(&host_manifest_path)
                .map_err(|e| crate::error::EngineError::Machine(e.to_string()))?;
        }
    }
    Ok(())
}

pub(super) fn sync_system_storage_manifests(data_dir: &Path, dst_storage: &Path) -> Result<()> {
    fs::create_dir_all(dst_storage)?;
    reconcile_system_storage_manifests_to_host_unlocked(data_dir)?;

    let Ok(entries) = fs::read_dir(data_dir.join(host::DATA)) else {
        return Ok(());
    };
    for entry in entries {
        let entry = entry?;
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if name.ends_with(STORAGE_MANIFEST_SUFFIX) && entry.path().is_file() {
            stage_regular_copy(&entry.path(), &dst_storage.join(name))?;
        }
    }
    Ok(())
}

fn migrate_legacy_storage_dir(data_dir: &Path, share_storage: &Path) -> Result<()> {
    let legacy_dir = data_dir.join("storage");
    let Ok(entries) = fs::read_dir(&legacy_dir) else {
        return Ok(());
    };
    for entry in entries {
        let entry = entry?;
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if !name.ends_with(STORAGE_MANIFEST_SUFFIX) || !entry.path().is_file() {
            continue;
        }
        fs::create_dir_all(share_storage)?;
        let dst = share_storage.join(name);
        if !dst.exists() {
            move_or_copy_file(&entry.path(), &dst)?;
        } else {
            let _ = fs::remove_file(entry.path());
        }
    }
    if fs::read_dir(&legacy_dir).is_ok_and(|mut it| it.next().is_none()) {
        let _ = fs::remove_dir(&legacy_dir);
    }
    Ok(())
}

fn guest_manifest_advances(host: &StorageManifest, guest: &StorageManifest) -> bool {
    if host.data.filesystem_uuid != guest.data.filesystem_uuid
        || host.metadata.filesystem_uuid != guest.metadata.filesystem_uuid
        || host.data.filename != guest.data.filename
        || host.metadata.filename != guest.metadata.filename
    {
        return false;
    }
    let host_ranks = (
        volume_state_rank(host.data.state),
        volume_state_rank(host.metadata.state),
        layout_rank(host.layout),
    );
    let guest_ranks = (
        volume_state_rank(guest.data.state),
        volume_state_rank(guest.metadata.state),
        layout_rank(guest.layout),
    );
    guest_ranks.0 >= host_ranks.0
        && guest_ranks.1 >= host_ranks.1
        && guest_ranks.2 >= host_ranks.2
        && guest_ranks > host_ranks
}

const fn volume_state_rank(state: VolumeState) -> u8 {
    match state {
        VolumeState::New => 0,
        VolumeState::Formatting => 1,
        VolumeState::Ready => 2,
    }
}

const fn layout_rank(layout: StorageLayout) -> u8 {
    match layout {
        StorageLayout::Fresh => 0,
        StorageLayout::LegacyMigration => 1,
        StorageLayout::Migrating => 2,
        StorageLayout::LegacyPair => 3,
        StorageLayout::Paired => 4,
    }
}
