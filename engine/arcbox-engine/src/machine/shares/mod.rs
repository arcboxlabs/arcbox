//! Role-tiered `VirtioFS` share computation (`V-02`).
//!
//! Instead of sharing the entire `<data_dir>` or monolithic `/private` into
//! every guest VM, each machine role receives only the shares its init and
//! runtime contract requires:
//! - [`GuestShareRole::DistroMachine`] and [`GuestShareRole::StorageRecovery`]
//!   mount `<data_dir>/share/agent` read-only at `arcbox` (containing only
//!   `bin/arcbox-agent`), with no implicit `/Users` or `/private` shares.
//! - [`GuestShareRole::SystemVm`] mounts `<data_dir>/share/system` read-write
//!   at `arcbox`, `/Users` read-write, `/private/tmp` and
//!   `/private/var/folders` read-write, and `/private/etc` read-only.

use std::path::{Path, PathBuf};

mod staging;
mod storage_manifest;
#[cfg(test)]
mod tests;

pub use staging::prepare_guest_shares;
pub(crate) use storage_manifest::reconcile_system_storage_manifests_to_host;

use arcbox_constants::paths::{share_agent_dir, share_system_dir};
use arcbox_constants::virtiofs::{
    MOUNT_PRIVATE_ETC, MOUNT_PRIVATE_TMP, MOUNT_PRIVATE_VAR_FOLDERS, MOUNT_USERS, TAG_ARCBOX,
    TAG_PRIVATE_ETC, TAG_PRIVATE_TMP, TAG_PRIVATE_VAR_FOLDERS, TAG_USERS,
};

use super::{DEFAULT_MACHINE_NAME, MachineConfig, MachineInfo, MachineMount, mount_tag};
use crate::vm::SharedDirConfig;

/// Privilege and filesystem-isolation tier for a guest VM's `VirtioFS` shares.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GuestShareRole {
    /// Primary Docker/container/sandbox System VM (`default` / `rosetta`).
    SystemVm,
    /// User-created Linux distribution machine (`abctl machine create`).
    DistroMachine,
    /// Disposable offline filesystem-check / repair VM (`abctl disk recover`).
    StorageRecovery,
}

impl MachineConfig {
    /// Derives the [`GuestShareRole`] for this machine configuration.
    #[must_use]
    pub fn share_role(&self) -> GuestShareRole {
        guest_share_role_for(
            &self.name,
            self.cmdline.as_deref(),
            self.distro.as_deref(),
            self.rootfs.is_some(),
        )
    }
}

impl MachineInfo {
    /// Derives the [`GuestShareRole`] for this registered machine.
    #[must_use]
    pub fn share_role(&self) -> GuestShareRole {
        guest_share_role_for(
            &self.name,
            self.cmdline.as_deref(),
            self.distro.as_deref(),
            self.disk_path.is_some() || self.distro.is_some(),
        )
    }
}

/// Classifies a machine's [`GuestShareRole`] from its identity and boot metadata.
#[must_use]
pub fn guest_share_role_for(
    name: &str,
    cmdline: Option<&str>,
    distro: Option<&str>,
    has_distro_rootfs: bool,
) -> GuestShareRole {
    if is_storage_recovery_machine(name, cmdline, distro, has_distro_rootfs) {
        GuestShareRole::StorageRecovery
    } else if !has_distro_rootfs
        && distro.is_none()
        && matches!(name, DEFAULT_MACHINE_NAME | "rosetta")
    {
        GuestShareRole::SystemVm
    } else {
        GuestShareRole::DistroMachine
    }
}

fn is_storage_recovery_machine(
    name: &str,
    cmdline: Option<&str>,
    distro: Option<&str>,
    has_distro_rootfs: bool,
) -> bool {
    if let Some(cmdline) = cmdline
        && cmdline.split_whitespace().any(|token| {
            token == "arcbox.storage_recovery=1" || token == "init=/sbin/arcbox-storage-recovery"
        })
    {
        return true;
    }
    !has_distro_rootfs
        && distro.is_none()
        && (name == "storage-check"
            || name.starts_with("storage-check-")
            || name == "storage-repair"
            || name.starts_with("storage-repair-"))
}

/// Computes the `VirtioFS` shares attached to a VM of `role`.
#[must_use]
pub fn vm_shared_dirs_for_role(
    data_dir: &Path,
    role: GuestShareRole,
    mounts: &[MachineMount],
) -> Vec<SharedDirConfig> {
    vm_shared_dirs_for_role_with_host_root(data_dir, Path::new("/"), role, mounts)
}

pub(crate) fn vm_shared_dirs_for_role_with_host_root(
    data_dir: &Path,
    host_root: &Path,
    role: GuestShareRole,
    mounts: &[MachineMount],
) -> Vec<SharedDirConfig> {
    match role {
        GuestShareRole::DistroMachine => {
            let mut arcbox = SharedDirConfig::new(
                share_agent_dir(data_dir).to_string_lossy().into_owned(),
                TAG_ARCBOX,
            );
            arcbox.read_only = true;
            let mut shared_dirs = vec![arcbox];
            for (index, mount) in mounts.iter().enumerate() {
                let mut share = SharedDirConfig::new(mount.host_path.clone(), mount_tag(index));
                share.read_only = mount.read_only;
                shared_dirs.push(share);
            }
            shared_dirs
        }
        GuestShareRole::StorageRecovery => {
            let mut arcbox = SharedDirConfig::new(
                share_agent_dir(data_dir).to_string_lossy().into_owned(),
                TAG_ARCBOX,
            );
            arcbox.read_only = true;
            vec![arcbox]
        }
        GuestShareRole::SystemVm => {
            // Only the allowlisted Linux-only `share/system` root opts into
            // HV VirtioFS DAX (ADR 0013). Host-data shares (`/Users`,
            // `/private/*`) keep `dax: false` so host-executed Mach-O pages
            // can never be mapped into guest Stage-2 page tables.
            let mut shared_dirs = vec![
                SharedDirConfig::new(
                    share_system_dir(data_dir).to_string_lossy().into_owned(),
                    TAG_ARCBOX,
                )
                .dax(),
            ];
            for (mount_point, tag, read_only) in [
                (MOUNT_USERS, TAG_USERS, false),
                (MOUNT_PRIVATE_TMP, TAG_PRIVATE_TMP, false),
                (MOUNT_PRIVATE_VAR_FOLDERS, TAG_PRIVATE_VAR_FOLDERS, false),
                (MOUNT_PRIVATE_ETC, TAG_PRIVATE_ETC, true),
            ] {
                let host_path = resolve_host_mount(host_root, mount_point);
                if host_path.is_dir() {
                    let mut share =
                        SharedDirConfig::new(host_path.to_string_lossy().into_owned(), tag);
                    share.read_only = read_only;
                    shared_dirs.push(share);
                }
            }
            shared_dirs
        }
    }
}

fn resolve_host_mount(host_root: &Path, absolute_mount: &str) -> PathBuf {
    if host_root == Path::new("/") {
        PathBuf::from(absolute_mount)
    } else {
        host_root.join(absolute_mount.trim_start_matches('/'))
    }
}
