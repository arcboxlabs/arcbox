use std::fs;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};

use arcbox_constants::paths::{share_agent_dir, share_system_dir};
use arcbox_constants::virtiofs::{
    TAG_ARCBOX, TAG_PRIVATE, TAG_PRIVATE_ETC, TAG_PRIVATE_TMP, TAG_PRIVATE_VAR_FOLDERS, TAG_USERS,
};
use arcbox_storage::{StorageLayout, StorageManifest, VolumeState};
use tempfile::tempdir;

use super::{
    GuestShareRole, guest_share_role_for, prepare_guest_shares,
    reconcile_system_storage_manifests_to_host, vm_shared_dirs_for_role_with_host_root,
};
use crate::machine::{DEFAULT_MACHINE_NAME, MachineConfig, MachineMount, MachineRootfs};

#[test]
fn role_classification_distinguishes_system_distro_and_storage_recovery() {
    assert_eq!(
        MachineConfig::default().share_role(),
        GuestShareRole::SystemVm
    );
    assert_eq!(
        guest_share_role_for("rosetta", Some("console=hvc0"), None, false),
        GuestShareRole::SystemVm
    );
    assert_eq!(
        guest_share_role_for(
            DEFAULT_MACHINE_NAME,
            Some("console=hvc0 init=/sbin/arcbox-storage-recovery arcbox.storage_recovery=1"),
            None,
            false,
        ),
        GuestShareRole::StorageRecovery
    );
    assert_eq!(
        guest_share_role_for("storage-check-op1", Some("console=hvc0"), None, false),
        GuestShareRole::StorageRecovery
    );
    assert_eq!(
        guest_share_role_for("storage-repair-op1", Some("console=hvc0"), None, false),
        GuestShareRole::StorageRecovery
    );

    let distro_cfg = MachineConfig {
        name: "dev".into(),
        distro: Some("ubuntu".into()),
        rootfs: Some(MachineRootfs {
            path: "/tmp/ubuntu.squashfs".into(),
            format: "squashfs".into(),
            shim: None,
        }),
        ..MachineConfig::default()
    };
    assert_eq!(distro_cfg.share_role(), GuestShareRole::DistroMachine);
}

#[test]
fn distro_and_recovery_shares_exclude_users_and_private_and_mount_agent_read_only() {
    let dir = tempdir().unwrap();
    let host_root = dir.path().join("host");
    for rel in ["Users", "private/tmp", "private/var/folders", "private/etc"] {
        fs::create_dir_all(host_root.join(rel)).unwrap();
    }
    let mounts = vec![
        MachineMount {
            host_path: "/Users/alice/work".into(),
            guest_path: "/work".into(),
            read_only: false,
        },
        MachineMount {
            host_path: "/Users/alice/ref".into(),
            guest_path: "/ref".into(),
            read_only: true,
        },
    ];

    let distro = vm_shared_dirs_for_role_with_host_root(
        dir.path(),
        &host_root,
        GuestShareRole::DistroMachine,
        &mounts,
    );
    assert_eq!(distro.len(), 3);
    assert_eq!(distro[0].tag, TAG_ARCBOX);
    assert_eq!(
        distro[0].host_path,
        share_agent_dir(dir.path()).to_string_lossy()
    );
    assert!(
        distro[0].read_only,
        "DistroMachine /arcbox must be read-only"
    );
    assert_eq!(distro[1].tag, "m0");
    assert!(!distro[1].read_only);
    assert_eq!(distro[2].tag, "m1");
    assert!(distro[2].read_only);
    assert!(
        distro
            .iter()
            .all(|s| s.tag != TAG_USERS && !s.tag.starts_with("private")),
        "DistroMachine must not receive /Users or /private shares"
    );
    assert!(
        distro.iter().all(|s| !s.dax),
        "DistroMachine shares must never opt into HV DAX"
    );

    let recovery = vm_shared_dirs_for_role_with_host_root(
        dir.path(),
        &host_root,
        GuestShareRole::StorageRecovery,
        &mounts,
    );
    assert_eq!(recovery.len(), 1);
    assert_eq!(recovery[0].tag, TAG_ARCBOX);
    assert_eq!(
        recovery[0].host_path,
        share_agent_dir(dir.path()).to_string_lossy()
    );
    assert!(
        recovery[0].read_only,
        "StorageRecovery /arcbox must be read-only"
    );
    assert!(
        !recovery[0].dax,
        "StorageRecovery /arcbox must not opt into HV DAX"
    );
}

#[test]
fn system_vm_shares_replace_monolithic_private_with_scoped_tiers_and_ro_etc() {
    let dir = tempdir().unwrap();
    let host_root = dir.path().join("host");
    for rel in [
        "Users",
        "private/tmp",
        "private/var/folders",
        "private/etc",
        "private/var/db",
    ] {
        fs::create_dir_all(host_root.join(rel)).unwrap();
    }

    let shares = vm_shared_dirs_for_role_with_host_root(
        dir.path(),
        &host_root,
        GuestShareRole::SystemVm,
        &[],
    );
    let summary: Vec<(&str, bool, bool)> = shares
        .iter()
        .map(|s| (s.tag.as_str(), s.read_only, s.dax))
        .collect();
    assert_eq!(
        summary,
        vec![
            (TAG_ARCBOX, false, true),
            (TAG_USERS, false, false),
            (TAG_PRIVATE_TMP, false, false),
            (TAG_PRIVATE_VAR_FOLDERS, false, false),
            (TAG_PRIVATE_ETC, true, false),
        ]
    );
    assert!(
        shares.iter().all(|s| s.tag != TAG_PRIVATE),
        "monolithic TAG_PRIVATE must never be attached"
    );
    assert_eq!(
        shares[0].host_path,
        share_system_dir(dir.path()).to_string_lossy()
    );
}

#[test]
fn agent_share_stages_only_arcbox_agent_and_materializes_symlinks() {
    let dir = tempdir().unwrap();
    let data = dir.path();
    fs::create_dir_all(data.join("bin")).unwrap();
    fs::write(data.join("bin/arcbox-agent"), b"agent-v1").unwrap();
    fs::set_permissions(
        data.join("bin/arcbox-agent"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    fs::write(data.join("bin/docker"), b"host-docker-cli").unwrap();
    fs::write(data.join("bin/vm-agent"), b"vm-agent").unwrap();

    // Seed stale files inside share/agent to verify pruning.
    let stale = share_agent_dir(data).join("bin/extra");
    fs::create_dir_all(stale.parent().unwrap()).unwrap();
    fs::write(&stale, b"stale").unwrap();
    fs::write(share_agent_dir(data).join("leaked.txt"), b"leak").unwrap();

    let root = prepare_guest_shares(data, GuestShareRole::DistroMachine).unwrap();
    assert_eq!(root, share_agent_dir(data));
    let staged = root.join("bin/arcbox-agent");
    assert_eq!(fs::read(&staged).unwrap(), b"agent-v1");
    assert_eq!(
        fs::metadata(&staged).unwrap().ino(),
        fs::metadata(data.join("bin/arcbox-agent")).unwrap().ino(),
        "regular binary on same filesystem should be hard-linked"
    );
    assert!(!root.join("bin/docker").exists());
    assert!(!root.join("bin/vm-agent").exists());
    assert!(!stale.exists());
    assert!(!root.join("leaked.txt").exists());

    // Symlinked dev binary must materialize as a regular file inside share/agent.
    let external = data.join("target-arcbox-agent");
    fs::write(&external, b"agent-dev-build").unwrap();
    fs::set_permissions(&external, fs::Permissions::from_mode(0o755)).unwrap();
    fs::remove_file(data.join("bin/arcbox-agent")).unwrap();
    symlink(&external, data.join("bin/arcbox-agent")).unwrap();

    prepare_guest_shares(data, GuestShareRole::StorageRecovery).unwrap();
    let meta = fs::symlink_metadata(&staged).unwrap();
    assert!(meta.file_type().is_file() && !meta.file_type().is_symlink());
    assert_eq!(fs::read(&staged).unwrap(), b"agent-dev-build");
}

#[test]
fn system_share_stages_allowlist_excludes_host_secrets_and_migrates_storage_manifest() {
    let dir = tempdir().unwrap();
    let data = dir.path();

    // Allowlisted artifacts.
    for (rel, body) in [
        ("bin/arcbox-agent", "agent"),
        ("bin/vm-agent", "vm-agent"),
        ("bin/dmsetup", "dmsetup"),
        ("boot/0.7.0/manifest.json", "{\"schema_version\":1}"),
        ("runtime/0.7.0/bin/dockerd", "dockerd-bin"),
        ("config/docker-engine.json", "{\"debug\":false}"),
        ("tls/ca.pem", "PUBLIC-CA"),
        ("log/agent.log", "old-agent-log"),
    ] {
        let path = data.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, body).unwrap();
    }

    // Sensitive or host-only files that MUST be excluded from share/system.
    for (rel, body) in [
        ("bin/docker", "host-path-cli"),
        ("bin/abctl", "host-abctl"),
        ("runtime/bin/firecracker", "legacy-unversioned-runtime-bin"),
        ("boot/0.7.0/kernel", "kernel-image"),
        ("boot/0.7.0/rootfs.erofs", "rootfs-image"),
        ("shell/arcbox.zsh", "shell-integration"),
        ("completions/_abctl", "completion"),
        ("ssh/id_ed25519", "PRIVATE-SSH-KEY"),
        ("machines/ubuntu/data.img", "distro-disk"),
        ("tls/ca-key.pem", "PRIVATE-CA-KEY"),
        ("config/extra.json", "extra"),
        ("log/daemon.log", "host-daemon-log"),
    ] {
        let path = data.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, body).unwrap();
    }

    // Provision a disk pair, then simulate a legacy `<data_dir>/storage/docker.storage.json`
    // layout by moving the manifest from `data/` to `storage/`.
    let data_img = data.join("data/docker.img");
    let meta_img = data.join("data/docker-meta.img");
    arcbox_storage::prepare_pair(&data_img, &meta_img, 4096, 4096).unwrap();
    let host_manifest = arcbox_storage::manifest_path(&data_img);
    fs::create_dir_all(data.join("storage")).unwrap();
    fs::rename(&host_manifest, data.join("storage/docker.storage.json")).unwrap();

    let sys = prepare_guest_shares(data, GuestShareRole::SystemVm).unwrap();
    assert_eq!(sys, share_system_dir(data));

    for expected in [
        "bin/arcbox-agent",
        "bin/vm-agent",
        "bin/dmsetup",
        "boot/0.7.0/manifest.json",
        "runtime/0.7.0/bin/dockerd",
        "config/docker-engine.json",
        "tls/ca.pem",
        "log/agent.log",
        "storage/docker.storage.json",
    ] {
        assert!(
            sys.join(expected).is_file(),
            "missing allowlisted {expected}"
        );
    }

    for forbidden in [
        "bin/docker",
        "bin/abctl",
        "runtime/bin",
        "boot/0.7.0/kernel",
        "boot/0.7.0/rootfs.erofs",
        "shell",
        "completions",
        "ssh",
        "machines",
        "data",
        "tls/ca-key.pem",
        "config/extra.json",
        "log/daemon.log",
    ] {
        assert!(
            !sys.join(forbidden).exists(),
            "forbidden host path leaked into SystemVm share: {forbidden}"
        );
    }
    assert!(
        !data.join("storage/docker.storage.json").exists(),
        "legacy storage manifest must be migrated out of <data_dir>/storage/"
    );
    assert!(
        host_manifest.is_file(),
        "migrated manifest must also restore host data/docker.storage.json coherence"
    );

    // Simulate guest formatting advancing `/arcbox/storage/docker.storage.json` to Ready/Paired.
    let share_manifest_path = sys.join("storage/docker.storage.json");
    let mut guest_manifest = StorageManifest::load(&share_manifest_path).unwrap();
    guest_manifest.data.state = VolumeState::Ready;
    guest_manifest.metadata.state = VolumeState::Ready;
    guest_manifest.layout = StorageLayout::Paired;
    guest_manifest.save(&share_manifest_path).unwrap();

    reconcile_system_storage_manifests_to_host(data).unwrap();
    let reconciled = StorageManifest::load(&host_manifest).unwrap();
    assert_eq!(reconciled.data.state, VolumeState::Ready);
    assert_eq!(reconciled.metadata.state, VolumeState::Ready);
    assert_eq!(reconciled.layout, StorageLayout::Paired);
}

#[test]
fn system_share_isolates_writable_inodes_heals_in_place_edits_and_is_thread_safe() {
    use std::io::Write as _;

    let dir = tempdir().unwrap();
    let data = dir.path();
    fs::create_dir_all(data.join("bin")).unwrap();
    fs::create_dir_all(data.join("runtime/0.7.0/bin")).unwrap();
    for (rel, body) in [
        ("bin/arcbox-agent", b"authentic-agent".as_slice()),
        ("bin/vm-agent", b"authentic-vm-agent".as_slice()),
        ("runtime/0.7.0/bin/dockerd", b"authentic-dockerd".as_slice()),
    ] {
        let p = data.join(rel);
        fs::write(&p, body).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let agent_root = prepare_guest_shares(data, GuestShareRole::DistroMachine).unwrap();
    let sys_root = prepare_guest_shares(data, GuestShareRole::SystemVm).unwrap();

    let host_ino = fs::metadata(data.join("bin/arcbox-agent")).unwrap().ino();
    let agent_ino = fs::metadata(agent_root.join("bin/arcbox-agent"))
        .unwrap()
        .ino();
    let sys_ino = fs::metadata(sys_root.join("bin/arcbox-agent"))
        .unwrap()
        .ino();
    assert_eq!(
        agent_ino, host_ino,
        "read-only share/agent may hardlink host binary"
    );
    assert_ne!(
        sys_ino, host_ino,
        "writable share/system must never share host binary inode"
    );
    assert_ne!(
        fs::metadata(sys_root.join("bin/vm-agent")).unwrap().ino(),
        fs::metadata(data.join("bin/vm-agent")).unwrap().ino()
    );
    assert_ne!(
        fs::metadata(sys_root.join("runtime/0.7.0/bin/dockerd"))
            .unwrap()
            .ino(),
        fs::metadata(data.join("runtime/0.7.0/bin/dockerd"))
            .unwrap()
            .ino()
    );

    // Simulate a guest root process opening `/arcbox/bin/arcbox-agent` O_WRONLY in-place.
    {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(sys_root.join("bin/arcbox-agent"))
            .unwrap();
        f.write_all(b"TAMPERED-IN-PLACE").unwrap();
    }
    assert_eq!(
        fs::read(data.join("bin/arcbox-agent")).unwrap(),
        b"authentic-agent",
        "host binary must remain untouched"
    );
    assert_eq!(
        fs::read(agent_root.join("bin/arcbox-agent")).unwrap(),
        b"authentic-agent",
        "DistroMachine read-only share must remain untouched"
    );

    // Next SystemVm share preparation heals the in-place tampering.
    prepare_guest_shares(data, GuestShareRole::SystemVm).unwrap();
    assert_eq!(
        fs::read(sys_root.join("bin/arcbox-agent")).unwrap(),
        b"authentic-agent"
    );

    // Concurrent calls across threads serialize cleanly without temp-file races.
    std::thread::scope(|scope| {
        for idx in 0..8 {
            scope.spawn(move || {
                let role = if idx % 2 == 0 {
                    GuestShareRole::SystemVm
                } else {
                    GuestShareRole::DistroMachine
                };
                prepare_guest_shares(data, role).unwrap();
            });
        }
    });
}
