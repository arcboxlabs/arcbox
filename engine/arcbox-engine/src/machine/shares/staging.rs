//! Host `VirtioFS` share root staging (`V-02`).

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::SystemTime;

use arcbox_constants::paths::{guest, host, share_agent_dir, share_system_dir};
use uuid::Uuid;

use super::GuestShareRole;
use crate::error::Result;

pub(super) static SHARE_STAGING_LOCK: Mutex<()> = Mutex::new(());

const SYSTEM_ALLOWED_ROOT_DIRS: &[&str] =
    &["bin", "boot", "runtime", "config", "tls", "log", "storage"];
const SYSTEM_ALLOWED_BINARIES: &[&str] = &["arcbox-agent", "vm-agent", "dmsetup"];

/// Prepares and synchronizes the isolated host `VirtioFS` share root for `role`,
/// returning the host path of the prepared share root.
///
/// # Errors
///
/// Returns an error if creating directories or staging allowlisted files fails.
pub fn prepare_guest_shares(data_dir: &Path, role: GuestShareRole) -> Result<PathBuf> {
    let _guard = SHARE_STAGING_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    match role {
        GuestShareRole::DistroMachine | GuestShareRole::StorageRecovery => {
            prepare_agent_share(data_dir)
        }
        GuestShareRole::SystemVm => prepare_system_share(data_dir),
    }
}

fn prepare_agent_share(data_dir: &Path) -> Result<PathBuf> {
    let root = share_agent_dir(data_dir);
    let bin_dir = root.join("bin");
    fs::create_dir_all(&bin_dir)?;
    prune_dir_except(&root, &["bin"])?;

    let src_agent = data_dir.join("bin/arcbox-agent");
    if fs::symlink_metadata(&src_agent).is_ok() {
        stage_hardlink_or_copy(&src_agent, &bin_dir.join("arcbox-agent"))?;
        prune_dir_except(&bin_dir, &["arcbox-agent"])?;
    } else {
        prune_dir_except(&bin_dir, &[])?;
    }
    Ok(root)
}

fn prepare_system_share(data_dir: &Path) -> Result<PathBuf> {
    let root = share_system_dir(data_dir);
    fs::create_dir_all(&root)?;
    prune_dir_except(&root, SYSTEM_ALLOWED_ROOT_DIRS)?;

    stage_system_binaries(data_dir, &root.join("bin"))?;
    stage_system_boot_manifests(data_dir, &root.join("boot"))?;
    stage_system_runtimes(data_dir, &root.join("runtime"))?;
    stage_single_optional_file(
        &data_dir
            .join(guest::CONFIG)
            .join(guest::DOCKER_ENGINE_CONFIG),
        &root.join(guest::CONFIG),
        guest::DOCKER_ENGINE_CONFIG,
    )?;
    stage_single_optional_file(
        &data_dir.join(guest::TLS).join(guest::TLS_CA_CERT),
        &root.join(guest::TLS),
        guest::TLS_CA_CERT,
    )?;
    prepare_system_logs(data_dir, &root.join(guest::LOG))?;
    super::storage_manifest::sync_system_storage_manifests(data_dir, &root.join("storage"))?;
    Ok(root)
}

fn stage_system_binaries(data_dir: &Path, dst_bin: &Path) -> Result<()> {
    fs::create_dir_all(dst_bin)?;
    let mut staged = Vec::with_capacity(SYSTEM_ALLOWED_BINARIES.len());
    for &name in SYSTEM_ALLOWED_BINARIES {
        if let Some(src) = resolve_guest_binary_source(data_dir, name) {
            stage_independent_clone_or_copy(&src, &dst_bin.join(name), true)?;
            staged.push(name);
        }
    }
    prune_dir_except(dst_bin, &staged)
}

fn resolve_guest_binary_source(data_dir: &Path, name: &str) -> Option<PathBuf> {
    let direct = data_dir.join("bin").join(name);
    if fs::metadata(&direct).is_ok_and(|meta| meta.is_file()) {
        return Some(direct);
    }
    if name == "arcbox-agent" {
        return None;
    }
    let mut newest: Option<(SystemTime, PathBuf)> = None;
    for (parent, sub) in [("boot", name), ("runtime", "bin")] {
        let Ok(entries) = fs::read_dir(data_dir.join(parent)) else {
            continue;
        };
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let Some(ver) = file_name.to_str() else {
                continue;
            };
            if ver.starts_with('.') || (parent == "runtime" && ver == "bin") {
                continue;
            }
            let candidate = if parent == "runtime" {
                entry.path().join(sub).join(name)
            } else {
                entry.path().join(sub)
            };
            if let Ok(meta) = fs::metadata(&candidate)
                && meta.is_file()
            {
                let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                if newest.as_ref().is_none_or(|(best, _)| mtime >= *best) {
                    newest = Some((mtime, candidate));
                }
            }
        }
    }
    newest.map(|(_, path)| path)
}

fn stage_system_boot_manifests(data_dir: &Path, dst_boot: &Path) -> Result<()> {
    fs::create_dir_all(dst_boot)?;
    let mut versions: Vec<String> = Vec::new();
    if let Ok(entries) = fs::read_dir(data_dir.join("boot")) {
        for entry in entries {
            let entry = entry?;
            let file_name = entry.file_name();
            let Some(version) = file_name.to_str() else {
                continue;
            };
            if version.starts_with('.') || !entry.path().is_dir() {
                continue;
            }
            let src_manifest = entry.path().join("manifest.json");
            if fs::metadata(&src_manifest).is_ok_and(|m| m.is_file()) {
                let dst_ver = dst_boot.join(version);
                fs::create_dir_all(&dst_ver)?;
                stage_regular_copy(&src_manifest, &dst_ver.join("manifest.json"))?;
                prune_dir_except(&dst_ver, &["manifest.json"])?;
                versions.push(version.to_owned());
            }
        }
    }
    let allowed: Vec<&str> = versions.iter().map(String::as_str).collect();
    prune_dir_except(dst_boot, &allowed)
}

fn stage_system_runtimes(data_dir: &Path, dst_runtime: &Path) -> Result<()> {
    fs::create_dir_all(dst_runtime)?;
    let mut versions: Vec<String> = Vec::new();
    if let Ok(entries) = fs::read_dir(data_dir.join("runtime")) {
        for entry in entries {
            let entry = entry?;
            let file_name = entry.file_name();
            let Some(version) = file_name.to_str() else {
                continue;
            };
            if version == "bin" || version.starts_with('.') || !entry.path().is_dir() {
                continue;
            }
            sync_directory_tree(&entry.path(), &dst_runtime.join(version))?;
            versions.push(version.to_owned());
        }
    }
    let allowed: Vec<&str> = versions.iter().map(String::as_str).collect();
    prune_dir_except(dst_runtime, &allowed)
}

fn sync_directory_tree(src_dir: &Path, dst_dir: &Path) -> Result<()> {
    fs::create_dir_all(dst_dir)?;
    let mut kept: HashSet<OsString> = HashSet::new();
    for entry in fs::read_dir(src_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        let src_path = entry.path();
        let dst_path = dst_dir.join(&name);
        let meta = fs::metadata(&src_path)?;
        if meta.is_dir() {
            if fs::symlink_metadata(&dst_path).is_ok_and(|m| !m.is_dir()) {
                fs::remove_file(&dst_path)?;
            }
            sync_directory_tree(&src_path, &dst_path)?;
            kept.insert(name);
        } else if meta.is_file() {
            if fs::symlink_metadata(&dst_path).is_ok_and(|m| m.is_dir()) {
                fs::remove_dir_all(&dst_path)?;
            }
            stage_independent_clone_or_copy(&src_path, &dst_path, false)?;
            kept.insert(name);
        }
    }
    for entry in fs::read_dir(dst_dir)? {
        let entry = entry?;
        if !kept.contains(&entry.file_name()) {
            remove_entry(&entry.path())?;
        }
    }
    Ok(())
}

fn stage_single_optional_file(src: &Path, dst_dir: &Path, file_name: &str) -> Result<()> {
    fs::create_dir_all(dst_dir)?;
    if fs::metadata(src).is_ok_and(|meta| meta.is_file()) {
        stage_regular_copy(src, &dst_dir.join(file_name))?;
        prune_dir_except(dst_dir, &[file_name])
    } else {
        prune_dir_except(dst_dir, &[])
    }
}

fn prepare_system_logs(data_dir: &Path, dst_log: &Path) -> Result<()> {
    fs::create_dir_all(dst_log)?;
    let Ok(entries) = fs::read_dir(data_dir.join(host::LOG)) else {
        return Ok(());
    };
    for entry in entries {
        let entry = entry?;
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if name.starts_with(host::AGENT_LOG) && entry.path().is_file() {
            let target = dst_log.join(name);
            if !target.exists() {
                move_or_copy_file(&entry.path(), &target)?;
            }
        }
    }
    Ok(())
}

/// Stages `src` into writable `share/system/` as an independent inode via APFS
/// CoW `clone_file` (falling back to streaming `fs::copy`), never sharing an
/// inode with `<data_dir>` or read-only `share/agent/`.
fn stage_independent_clone_or_copy(src: &Path, dst: &Path, force_refresh: bool) -> Result<()> {
    let real_src = if fs::symlink_metadata(src)?.file_type().is_symlink() {
        fs::canonicalize(src)?
    } else {
        src.to_path_buf()
    };
    let src_meta = fs::metadata(&real_src)?;
    let src_mode = src_meta.permissions().mode() & 0o777;
    if !force_refresh
        && let Ok(dst_meta) = fs::symlink_metadata(dst)
        && dst_meta.is_file()
        && !(dst_meta.dev() == src_meta.dev() && dst_meta.ino() == src_meta.ino())
        && dst_meta.nlink() == 1
        && dst_meta.len() == src_meta.len()
        && (dst_meta.permissions().mode() & 0o777) == src_mode
        && dst_meta
            .modified()
            .ok()
            .zip(src_meta.modified().ok())
            .is_some_and(|(d, s)| d >= s)
    {
        return Ok(());
    }
    let tmp = temp_sibling(dst);
    let _ = fs::remove_file(&tmp);
    if super::super::clone_file(&real_src, &tmp).is_err() {
        let _ = fs::remove_file(&tmp);
        fs::copy(&real_src, &tmp)?;
    }
    fs::set_permissions(&tmp, fs::Permissions::from_mode(src_mode))?;
    if let Err(err) = fs::rename(&tmp, dst) {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }
    Ok(())
}

fn stage_hardlink_or_copy(src: &Path, dst: &Path) -> Result<()> {
    let link_meta = fs::symlink_metadata(src)?;
    if link_meta.file_type().is_symlink() {
        return stage_regular_copy(src, dst);
    }
    if let Ok(dst_meta) = fs::symlink_metadata(dst)
        && !dst_meta.file_type().is_symlink()
        && dst_meta.dev() == link_meta.dev()
        && dst_meta.ino() == link_meta.ino()
    {
        return Ok(());
    }
    let tmp = temp_sibling(dst);
    let _ = fs::remove_file(&tmp);
    match fs::hard_link(src, &tmp) {
        Ok(()) => Ok(fs::rename(&tmp, dst)?),
        Err(_) => {
            let _ = fs::remove_file(&tmp);
            stage_regular_copy(src, dst)
        }
    }
}

pub(super) fn stage_regular_copy(src: &Path, dst: &Path) -> Result<()> {
    let src_bytes = fs::read(src)?;
    let src_mode = fs::metadata(src)?.permissions().mode();
    if let Ok(dst_meta) = fs::symlink_metadata(dst)
        && dst_meta.is_file()
        && (dst_meta.permissions().mode() & 0o777) == (src_mode & 0o777)
        && fs::read(dst).is_ok_and(|existing| existing == src_bytes)
    {
        return Ok(());
    }
    let tmp = temp_sibling(dst);
    let _ = fs::remove_file(&tmp);
    fs::write(&tmp, &src_bytes)?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(src_mode & 0o777))?;
    fs::rename(&tmp, dst)?;
    Ok(())
}

pub(super) fn move_or_copy_file(src: &Path, dst: &Path) -> Result<()> {
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(_) => {
            stage_regular_copy(src, dst)?;
            fs::remove_file(src)?;
            Ok(())
        }
    }
}

fn temp_sibling(dst: &Path) -> PathBuf {
    let name = dst
        .file_name()
        .map_or_else(|| "staged".to_owned(), |n| n.to_string_lossy().into_owned());
    dst.with_file_name(format!(".{name}.staging.{}", Uuid::new_v4().simple()))
}

fn prune_dir_except(dir: &Path, allowed: &[&str]) -> Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    for entry in entries {
        let entry = entry?;
        let keep = entry
            .file_name()
            .to_str()
            .is_some_and(|name| allowed.contains(&name));
        if !keep {
            remove_entry(&entry.path())?;
        }
    }
    Ok(())
}

fn remove_entry(path: &Path) -> Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    if meta.is_dir() {
        fs::remove_dir_all(path)?;
    } else {
        fs::remove_file(path)?;
    }
    Ok(())
}
