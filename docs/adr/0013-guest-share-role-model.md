# ADR 0013: Guest VirtioFS shares are tiered by `GuestShareRole`, with isolated `share/system` and read-only `share/agent` roots and decomposed `/private`

- Status: accepted (2027-01-01)
- Deciders: ArcBox maintainers
- Commits / PRs: `3b515cbf`, `69fde109..d7b86a62`, `a0209ba6`, `38e87f0d..08045663`, `1045b30d`, `2ed8f298`, `2e60b36c`, `74954018`, `4f19f610`, `43fb2243`, `5ba8f2dd..e9bdc93c`, `1e2a05a6`
- Evidence: [2027-01-01 P0 security hardening and P-01..P-07 log](../logs/2027-01-01-p0-hardening-and-p01-p07.md) (items `V-02`, `V-03`, `V-07`)

## Context

Prior to this change, `vm_shared_dirs()` attached the same three writable VirtioFS shares to every guest VM regardless of role: the entire host `~/.arcbox` data directory (tag `arcbox`), `/Users` (tag `users`), and the entire `/private` hierarchy (tag `private`). In addition, the HV and QEMU/vhost-user backends dropped `SharedDirConfig::read_only` when constructing `FuseDispatcher`, and `PassthroughFs` resolved guest paths by string concatenation without `O_NOFOLLOW`, allowing symlink traversal outside a share root.

Any compromised guest — including an untrusted user Distro VM or an escaped container in the System VM — could therefore overwrite host-executed binaries (`~/.arcbox/runtime/bin/docker`), host SSH keys (`~/.arcbox/ssh/`, `~/.ssh/`), shell init scripts, or sibling VM disks directly over VirtioFS, or remount a `:ro` directory writable and escape through symlinks.

## Decision

1. **`GuestShareRole` classifies every VM's VirtioFS surface** (`engine/arcbox-engine/src/machine/shares/mod.rs`):
   - `GuestShareRole::SystemVm` (`default`, `rosetta`): receives `<data_dir>/share/system` (RW, tag `arcbox`), `/Users` (RW, tag `users`), `/private/tmp` (RW, tag `private-tmp`), `/private/var/folders` (RW, tag `private-var-folders`), and `/private/etc` (RO, tag `private-etc`).
   - `GuestShareRole::DistroMachine`: receives `<data_dir>/share/agent` (RO, tag `arcbox`) plus only explicit user-configured mounts (`abctl machine create -m host:guest[:ro|:rw]`). No implicit `/Users` or `/private` shares are attached.
   - `GuestShareRole::StorageRecovery`: receives only `<data_dir>/share/agent` (RO, tag `arcbox`).
2. **Isolated staging directories replace sharing `<data_dir>` directly** (`engine/arcbox-engine/src/machine/shares/staging.rs`):
   - `<data_dir>/share/agent/` contains only `bin/arcbox-agent` (hardlink or copy, mounted read-only).
   - `<data_dir>/share/system/` is synchronized under `SHARE_STAGING_LOCK` with an explicit allowlist: `bin/{arcbox-agent,vm-agent,dmsetup}`, `boot/<ver>/manifest.json`, `runtime/<ver>/`, `config/docker-engine.json`, `tls/ca.pem`, `log/`, and `storage/docker.storage.json`. Binaries and runtime trees staged into writable `share/system/` use independent inodes (APFS CoW clone or copy, never hardlinks into `<data_dir>` or `share/agent/`). Host `$PATH` directories (`bin/abctl`, `runtime/bin/`), `shell/`, `completions/`, `ssh/`, `machines/`, `run/`, and `data/docker*.img` are never exposed in any share root.
3. **System VM `/private` is decomposed over a read-only `tmpfs`** (`guest/arcbox-agent/src/init.rs`):
   - `arcbox-agent` mounts a `tmpfs` at `/private`, creates `/private/tmp`, `/private/var/folders`, and `/private/etc`, remounts `/private` read-only, and mounts `private-tmp` (RW), `private-var-folders` (RW), and `private-etc` (RO). Fallback to legacy monolithic `private` occurs only when none of the three split tags are exported.
4. **Read-only shares are enforced host-side and never crash guest logging**:
   - `FsConfig::read_only` and `FuseDispatcher` enforce `EROFS` on HV and QEMU/vhost-user for every write/metadata-mutating FUSE opcode, writable open flag, and writable DAX mapping, so guest `mount -o remount,rw` cannot bypass `:ro`.
   - `PassthroughFs` anchors all operations to the share root directory FD using `openat(O_NOFOLLOW)` / `O_SYMLINK` / `XATTR_NOFOLLOW` and verified `(st_dev, st_ino)` DAX mappings, preventing symlink escape out of any share root.
   - `SizeRotatingWriter::try_new` and `arcbox-agent` fall back to `/dev/hvc1` console logging when `/arcbox` is read-only (`EROFS`/`EACCES`).
5. **Docker containers cannot bind-mount ArcBox control-plane or host configuration roots** (`app/arcbox-docker/src/host_path/guard.rs`):
   - `MountPolicy` rejects container bind mounts and `local` bind volumes targeting guest `/arcbox`, host `<data_dir>` / `~/.arcbox`, `~/.config/arcbox` (`$XDG_CONFIG_HOME/arcbox`), or guest `/proc/<pid>/{root,cwd,fd,map_files}` and `/dev/fd` magic links, walking symlinks and canonical ancestors before forwarding to `dockerd`.

## Consequences

- Distro VMs and offline storage-recovery VMs can no longer read or modify host `~/.arcbox`, `/Users`, or `/private` unless the user explicitly mounts a host directory with `-m`.
- System VM guest logs live under `<data_dir>/share/system/log/`, and host-side storage manifest sync reconciles `share/system/storage/` back to `<data_dir>/data/`.
- `abctl machine create -m host:guest:ro` is now enforced at the host FUSE layer on HV and QEMU as well as VZ.
- Any future change adding a file to the System VM guest surface must add it to `prepare_system_share` using independent inodes and must never re-expose `<data_dir>` wholesale or hardlink host-executed binaries into a writable guest share.

## Alternatives considered

- Keeping `~/.arcbox` mounted read-write and relying on guest file permissions: rejected because guest `root` owns the mount and host VirtioFS runs as the macOS login user.
- Making the System VM `arcbox` share entirely read-only: rejected in this phase because the System VM agent writes logs and storage manifest updates under `/arcbox/{log,storage}`; isolating `share/system/` with independent inodes achieves host-binary protection without breaking the existing agent contract.
- Allowing Distro machines to share `/Users` by default: rejected because untrusted Distro workloads should not receive implicit read-write access to `~/.ssh` and user documents.
