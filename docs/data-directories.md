# Data Directories

This document describes every filesystem path that ArcBox reads, writes, or
manages at runtime. Paths are grouped by location and annotated with the
component responsible for creating them.

**Components**: daemon (`arcbox-daemon`), cli (`abctl`), helper (`arcbox-helper`),
desktop (`ArcBox.app`), agent (`arcbox-agent`, runs inside the guest VM),
launchd (macOS system).

---

## 1. `~/.arcbox/` — User Data Root

Default data directory. Resolved by `dirs::home_dir().join(".arcbox")`;
falls back to `/var/lib/arcbox` when `HOME` is unset. The daemon accepts `--data-dir`. Use `abctl boot --data-dir PATH` to select a separate directory for boot prefetch, status, list, and clear. The boot override takes precedence over the configured data directory.

**Defined in**: `app/arcbox-daemon/src/startup.rs` (`resolve_data_dir`),
`app/arcbox-core/src/config.rs`.

### 1.1 `run/` — Runtime State

Created by daemon on startup with mode `0700` (socket bind tightens only the runtime directory or parent directories it creates). User-owned Unix sockets (`docker.sock`, `arcbox.sock`, and HV sandbox VMM sockets) are bound with mode `0600`. Cleaned on next launch if stale.

| Path | Purpose | Creator |
|------|---------|---------|
| `run/daemon.pid` | Daemon PID file (stale-process detection) | daemon |
| `run/docker.sock` | Docker-compatible API Unix socket | daemon |
| `run/arcbox.sock` | gRPC API Unix socket | daemon |
| `run/qemu/<uuid>.pid` | Pidfile of a running QEMU (QEMU backend), locked by QEMU while it runs; a starting daemon stops every QEMU that still holds one and removes the file | QEMU |

### 1.2 `log/` — Logs

Daemon and helper use `arcbox-logging` with size-based rotation (10 MB per
file, 5 rotated files max) and JSON format. Guest logs (agent, containerd,
dockerd) are plain text without rotation.

| Path | Format | Rotation | Creator |
|------|--------|----------|---------|
| `log/daemon.log` | JSON | size-based (10 MB × 5) | daemon (tracing-appender) |
| `share/system/log/agent.log` | text | none | System VM agent (via `share/system/` VirtioFS) |
| `share/system/log/containerd.log` | text | none | System VM agent (via `share/system/` VirtioFS) |
| `share/system/log/dockerd.log` | text | none | System VM agent (via `share/system/` VirtioFS) |

Guest logs for `DistroMachine` and `StorageRecovery` VMs fall back to `/dev/hvc1` console output because their `/arcbox` share (`share/agent/`) is mounted read-only. Legacy `log/agent.log*` files are migrated into `share/system/log/` during share staging.

Rotated daemon files: `daemon.log.1`, `daemon.log.2`, etc.

Use `abctl logs` to view logs (supports `--follow` and `--component`).

### 1.3 `data/` — Persistent Data

Defined in `app/arcbox-core/src/config.rs`.

| Path | Purpose | Creator |
|------|---------|---------|
| `data/images/` | Image storage | daemon |
| `data/containers/` | Container metadata | daemon |
| `data/machines/` | Linux machines: `<name>/config.toml` and `<name>/data.img` (the btrfs data disk; a clone's is a copy-on-write clone of its source's). `.export-*` / `.import-*` are staging directories of an export or import in progress, swept at daemon start | daemon |
| `data/volumes/` | Named volumes | daemon |
| `data/docker.img` | Docker persistent disk image (Btrfs) | daemon |
| `data/docker-meta.img` | Docker metadata disk image (ext4, fsync-hot boltdb state); paired with `docker.img` — back up or move the two together | daemon |
| `data/docker.storage.json` | Paired image identities, filesystem UUIDs, and durable initialization/migration state | daemon and guest agent |

Runtime storage is a set of two images and one manifest. The Rosetta VM uses `docker-rosetta.img`, `docker-rosetta-meta.img`, and `docker-rosetta.storage.json`. Stop the VM before preserving the complete set. A copy has new host file identities; recovery must verify its filesystem UUIDs and explicitly rebind those identities before normal boot. Copying or restoring the pair in place is the same case: startup reports the image as replaced and holds the runtime, and `abctl disk recover` rebinds the pair once its preserved copies pass the offline check. Do not delete a manifest to bypass a failed identity check.

Normal startup never reformats an existing image or recreates a missing member of a recorded pair. New images receive an exclusive provisioning identity; the guest consumes that authority durably before formatting. An unreadable signature, damaged filesystem, or interrupted format enters recovery instead of starting an empty Docker state. Ordinary boot does not run `e2fsck -y`.

Every System VM start and reboot requires a staged `bin/arcbox-agent` with the storage recovery capability. The host checks the binary before starting the VM because an older agent can mount storage before the protocol handshake. All agent sessions require protocol version 7 or later; version 6 is incompatible, including for observations.

An upgrade from an older Btrfs-only installation requires readable original metadata databases and no retired `.pre-ext4` sources before the new metadata volume can be formatted. Empty mountpoint stubs are ambiguous and require recovery. The migration retains its existing copy, sync, and retire sequence; a recorded migration resumes without treating retired data as a new installation. See [the storage contract](../common/arcbox-storage/README.md).

`storage-recovery/` belongs to the daemon's data directory and is removed with that directory on uninstall. Each operation retains both copy-on-write disk snapshots, the original manifest bytes, and check reports in `storage-recovery/<operation-id>/`. Preservation requires APFS `clonefile` on macOS or a filesystem that supports `FICLONE` on Linux. The daemon does not fall back to a dense copy of a sparse disk.

`abctl disk check` stops workloads, preserves the pair, and checks the unmounted copies with `btrfs check --readonly` and `e2fsck -fn`. The System VM remains stopped. `abctl disk recover` performs the same checks and restarts only after they pass. Recovery then verifies file creation, file and directory `fsync`, read-back, and removal on both original volumes. A local Docker image import and container create/start/write/sync/read/wait/remove cycle must also pass before recovery reports success. Recovery never reformats a disk or deletes a preserved pair, and repairs only the findings [ADR 0005](adr/0005-storage-recovery-repairs-listed-findings-on-a-copy.md) lists: today, Btrfs free space tree entries without a block group. Recover then rebuilds the tree on a clone in `storage-recovery/<operation-id>/repair/` and replaces the live data image with it by rename once a read-only check of the clone is clean; the preserved copy keeps the original. Check-only reports the finding and changes nothing.

`storage-recovery/hold` prevents automatic and direct System VM starts while an offline check or an unverified recovery needs attention. Do not delete this file to bypass recovery. `storage-recovery/status.json` records the latest operation and outcome. A client disconnect does not cancel the daemon-owned operation; clients recover its outcome through `WatchSetupStatus.storage_recovery`. If the daemon restarts with a nonterminal record, the daemon restores the boot hold and reports an interrupted, unverified result. The control plane remains available for another explicit recovery attempt.

Storage health is independent of Docker readiness. A read-only or unavailable volume blocks known write operations while resource listing, stop, and diagnostic requests remain available. Unknown observations from older or disconnected agents do not imply writable storage. Recovery additionally excludes migration execution, backend changes, and resource changes. The recovery rootfs must contain `/sbin/arcbox-storage-recovery`; that entry point verifies the guest binary's recovery capability before executing the dedicated mode.

### 1.4 `boot/` — Boot Asset Cache

See also [boot-assets.md](boot-assets.md).

| Path | Purpose | Creator |
|------|---------|---------|
| `boot/{version}/manifest.json` | Asset manifest with SHA256 checksums | daemon (download / bundle seed) |
| `boot/{version}/kernel` | Linux kernel binary | daemon (download / bundle seed) |
| `boot/{version}/rootfs.erofs` | Read-only EROFS root filesystem | daemon (download / bundle seed) |

Assets are version-keyed. The daemon downloads them on first launch if not
already cached. When running inside the Desktop app bundle, they are seeded
from `Contents/Resources/assets/{version}/` to avoid a network round-trip.

### 1.5 `runtime/` — Runtime Binaries

| Path | Purpose | Creator |
|------|---------|---------|
| `runtime/bin/` | Host Docker CLI tools (verified against pinned binary SHA-256 digests and installed atomically; never exposed inside guest VirtioFS shares) | daemon (bundle seed) / `arcbox-docker-tools` |
| `runtime/{version}/bin/` | Guest dockerd, containerd, runc, etc. | daemon (bundle seed) |
| `runtime/{version}/kernel/` | Sandbox guest kernel | daemon (bundle seed) |
| `runtime/qemu/{version}/` | QEMU build for a Mac without hardware virtualization (`bin/`, `lib/`, `licenses/`), with `.lock` and `.downloads/` beside it | daemon (download), cli (`abctl qemu import`) |

Seeded from `Contents/Resources/runtime/` when running inside the app bundle,
except `runtime/qemu/`: the daemon downloads the build `assets.lock` pins
only on a Mac that needs it, and keeps only that version.
Each guest generation is exposed via VirtioFS at
`/arcbox/runtime/{version}/` as a transport source. The agent verifies each
manifest entry and materializes it onto the guest Btrfs data disk before
execution.

### 1.6 `bin/` — User Executables

| Path | Purpose | Creator |
|------|---------|---------|
| `bin/abctl` | CLI symlink | cli (`abctl setup install`) |
| `bin/arcbox-daemon` | Fallback daemon binary path | cli |
| `bin/arcbox-agent` | Guest agent binary | daemon (bundle seed / boot cache) |
| `bin/vm-agent` | Sandbox microVM init binary (guest sees `/arcbox/bin/vm-agent`) | daemon (bundle seed / boot cache) |

### 1.7 `shell/` — Shell Integration

Generated by `abctl setup install`.

| Path | Purpose |
|------|---------|
| `shell/init.zsh` | Zsh init script (sourced from `~/.zprofile`) |
| `shell/init.bash` | Bash init script (sourced from `~/.bash_profile`) |
| `shell/init.fish` | Fish init script (sourced from `~/.config/fish/config.fish`) |

### 1.8 `completions/` — Shell Completions

| Path | Purpose |
|------|---------|
| `completions/zsh/_abctl` | Zsh completion for abctl |
| `completions/zsh/_docker` | Zsh completion for docker |
| `completions/bash/abctl` | Bash completion for abctl |
| `completions/bash/docker` | Bash completion for docker |
| `completions/fish/abctl.fish` | Fish completion for abctl |
| `completions/fish/docker.fish` | Fish completion for docker |

---

### 1.9 `config/` — Host-Rendered Guest Configuration

Written by the daemon before every System VM boot, read by the guest agent at
init through the `arcbox` VirtioFS share (`/arcbox/config/`).

| Path | Purpose | Creator |
|------|---------|---------|
| `config/docker-engine.json` | The operator's `dockerd` `daemon.json` overrides from `[docker]` in `config.toml` (`registry_mirrors`, `insecure_registries`, `[docker.engine]`). Absent when the section is empty. The guest merges it over the keys ArcBox manages. | daemon |

### 1.10 `tls/` — Local CA for Container Domains

The macOS daemon keeps the CA key and certificate in the user's Keychain.
The guest sends CSRs to the host and retains only leaf keys in memory.
The shared directory contains the public certificate for client trust. Trust model:
`common/arcbox-local-ca/src/lib.rs`.

| Path | Purpose | Creator |
|------|---------|---------|
| `tls/ca.pem` | Public CA certificate, name-constrained to `arcbox.local`; native user-session authorization sets Admin TLS trust, and the helper stores the System Keychain copy | daemon |
| `tls/ca-key.pem` | Legacy private key; removed before VM boot | legacy daemon |
| `tls/identity.json` | Public root identities and durable rotation phase; contains no private key | daemon |
| `tls/operation.lock` | Serializes identity changes, trust, repair, and revocation for this profile | daemon; CLI |

Deleting only `tls/ca.pem` does not rotate the Keychain CA: the daemon exports the selected public certificate again. Preserve `tls/identity.json`; it selects the current root and retains unfinished rotation identities. If the replacement slot exists without this record, ArcBox stops CA preparation instead of choosing an identity. The primary Keychain label is `dev.arcbox.local-ca.v2:<canonical tls directory>`; the replacement label adds `:replacement`.

Migration generates a new key and removes the old shared key. A login-session action revokes the old certificate's trust before replacing `ca.pem`. The old public certificate stays in place if trust removal fails, so authorization can retry. `abctl tls untrust` includes the current, pending, retired, and separately published roots. Uninstall deletes their user Keychain identities only after all trust revocations succeed.

CA trust is independent of VM and Docker startup. Desktop invokes `abctl tls trust` in the login user's session after a deliberate managed HTTPS action. macOS authorizes trust changes separately from helper installation; correct existing trust needs no new prompt. Migration also removes legacy User trust for an unchanged certificate, because User settings override Admin policy. Development and isolated instances do not install trust automatically. `abctl tls status` checks Admin trust, the System Keychain copy, and absence of legacy User trust. `abctl tls untrust` revokes Admin and legacy User trust before removing that copy. Trust, repair, and revocation hold `operation.lock` through authorization, so concurrent commands for the same profile fail without opening another prompt.

### 1.11 `ssh/` — SSH Server

Created by the daemon (0700) the first time its SSH server starts
(`ssh <machine>@arcbox`, `app/arcbox-ssh`). Keys are generated once and kept.

| Path | Purpose | Creator |
|------|---------|---------|
| `ssh/ssh_host_ed25519_key` | Server host key (0600) | daemon |
| `ssh/id_ed25519` | The one client key the server accepts (0600) | daemon |
| `ssh/config` | OpenSSH client config: `Host arcbox` (`arcbox-dev` for the development profile) with the bound port and that key; rewritten on every start, removed when the server cannot bind | daemon |
| `ssh/known_hosts` | Pins the host key for the `config` above (`HostKeyAlias`) | daemon |

### 1.12 `share/` — Isolated Guest VirtioFS Roots

Staged by the engine before VM boot (`engine/arcbox-engine/src/machine/shares/staging.rs`, [ADR 0013](adr/0013-guest-share-role-model.md)) so guests never mount `~/.arcbox/` directly:

| Path | Role | Mode | Contents |
|------|------|------|----------|
| `share/agent/` | `DistroMachine`, `StorageRecovery` | RO | `bin/arcbox-agent` only |
| `share/system/` | `SystemVm` (`default`, `rosetta`) | RW | Allowlisted `bin/{arcbox-agent,vm-agent,dmsetup}`, `boot/{version}/manifest.json`, `runtime/{version}/`, `config/docker-engine.json`, `tls/ca.pem`, `log/`, and `storage/docker.storage.json` (independent CoW/copied inodes; host `$PATH` tools, `ssh/`, `machines/`, `run/`, and disk images stay outside) |

---

## 2. Configuration Files

| Path | Purpose | Creator |
|------|---------|---------|
| `~/.config/arcbox/config.toml` | User configuration (`$XDG_CONFIG_HOME/arcbox/config.toml` when set). Read last, so it wins. | user (manual) |
| `~/Library/Application Support/arcbox/config.toml` | macOS-only compatibility location (`dirs::config_dir()`); read before the XDG path. | user (manual) |
| `/etc/arcbox/config.toml` | System-wide configuration | admin (manual) |

Defined in `app/arcbox-core/src/config.rs` (`user_config_paths`,
`system_config_path`). Precedence, lowest first: built-in defaults, the
system file, the user files above, then `ARCBOX_*` environment variables.

---

## 3. Privileged Paths (Require Root)

Defined in `common/arcbox-constants/src/paths.rs`, `privileged` module.
See also [helper.md](helper.md) for versioning, threat model, and ownership rules.

| Path | Purpose | Creator |
|------|---------|---------|
| `/usr/local/libexec/arcbox-helper` | Privileged helper binary | cli (`abctl _install`) |
| `/Library/LaunchDaemons/com.arcboxlabs.desktop.helper.plist` | Helper LaunchDaemon (socket-activation) | cli (`abctl _install`) |
| `/var/run/arcbox-helper.sock` | Helper socket (created by launchd) | launchd |
| `/var/run/arcbox-helper-install.lock` | Shared installation lock, held through the final readiness check and retained through uninstall until reboot | cli (`abctl _install`) |
| `/var/run/docker.sock` | Symlink → `~/.arcbox/run/docker.sock` | helper |
| `/etc/resolver/arcbox.local` | macOS DNS resolver file | helper |
| `/var/log/arcbox/` | Privileged helper log directory | helper |
| `/var/log/arcbox/helper.log` | Privileged helper log file (JSON, size-rotated) | helper |

---

## 4. `/usr/local/bin/` — System Symlinks

Created by the privileged helper. Removed by `abctl uninstall`.

| Path | Target | Creator |
|------|--------|---------|
| `/usr/local/bin/docker` | App bundle `Contents/MacOS/xbin/docker` | helper |
| `/usr/local/bin/docker-buildx` | App bundle xbin | helper |
| `/usr/local/bin/docker-compose` | App bundle xbin | helper |
| `/usr/local/bin/docker-credential-osxkeychain` | App bundle xbin | helper |
| `/usr/local/bin/abctl` | App bundle or `~/.arcbox/bin/abctl` | desktop / cli |
| `/usr/local/bin/arcbox-daemon` | Daemon binary from the `curl \| bash` installer | cli (`scripts/install.sh`) |

The list of Docker CLI tools is defined in
`common/arcbox-constants/src/paths.rs` (`DOCKER_CLI_TOOLS`). A link is
ArcBox's only when it points into an ArcBox bundle's `xbin/`
(`is_arcbox_owned`); OrbStack links its own CLI tools from the same layout
(`/Applications/OrbStack.app/Contents/MacOS/xbin/docker`), and those are
never replaced or removed.

The Homebrew cask links `abctl` from Homebrew's bin directory
(`/opt/homebrew/bin/abctl` on Apple Silicon) instead; that link is Homebrew's.

---

## 4.1 Other Host State

Not files under a fixed directory, but state ArcBox leaves on the Mac.

| State | Created by | Removed by |
|-------|-----------|------------|
| `/etc/hosts` line `127.0.0.1 ArcBox # managed by arcbox-helper` | helper (`hosts_alias_install`), so the `~/ArcBox/docker` mount shows `ArcBox` as its source | `abctl uninstall` |
| `~/ArcBox/`: the host mount root, a plain directory holding every guest filesystem the daemon shows the user (ADR 0003). `ARCBOX_HOST_MOUNT_DIR` moves it (test daemons keep it in their data dir). At startup the daemon force-unmounts whatever a previous daemon left under it — their servers died with it — and the pre-ADR-0003 layout (section 10) | daemon (`startup::host_mounts`) | `abctl uninstall`, when nothing but the daemon's directories is left in it |
| `~/ArcBox/docker`: read-only NFSv4 mount of the guest's Docker data; the containerd data root is the child export at `docker/containerd`, mounted by the NFS client on its own | daemon (`nfs_mount`) | daemon on shutdown; `abctl uninstall` when a daemon left it |
| `~/ArcBox/machines/<name>`: read-write NFSv3 mount of a running machine's root filesystem, served by the machine's agent on its bridge NIC; the mount point exists only while the machine runs | daemon (`machine_mount`) | daemon when the machine stops or is removed and on shutdown; `abctl uninstall` when a daemon left one |
| Default file Keychain: per-profile CA key and public certificate; System Keychain and Admin trust: public certificate trusted for TLS servers | daemon; privileged helper | `abctl tls untrust` removes trust and the System certificate; `abctl uninstall` also removes the profile's user Keychain identity |
| `~/.kube/config`: the `arcbox` context, cluster and user; `~/.arcbox/kube/` | user (`abctl k8s enable`) | `abctl k8s disable`, `abctl uninstall` |
| Login Items entry for the daemon (BTM database) | desktop (SMAppService) | the Desktop app when it quits |

---

## 5. Docker CLI Configuration

Defined in `app/arcbox-docker/src/context.rs`.

| Path | Purpose | Creator |
|------|---------|---------|
| `~/.docker/config.json` | Docker current-context setting | cli (`abctl docker enable`) |
| `~/.docker/contexts/meta/{sha256}/meta.json` | Docker context metadata | cli |
| `~/.docker/.arcbox-previous-context` | Previous context name (for restore on disable) | cli |

### 5.1 OpenSSH Client Configuration

Opt-in: nothing touches it unless the user runs the command.

| Path | Purpose | Creator |
|------|---------|---------|
| `~/.ssh/config` | One `Include ~/.arcbox/ssh/config` line (with a marker comment) at the top, so `ssh <machine>@arcbox` works in every OpenSSH client; the rest of the file, a symlink to it, and its mode are kept | cli (`abctl ssh install`, removed by `abctl ssh uninstall`) |

---

## 6. LaunchAgent / LaunchDaemon Plists

| Path | Purpose | Creator |
|------|---------|---------|
| `/Library/LaunchDaemons/com.arcboxlabs.desktop.helper.plist` | Helper (system-level, socket-activation) | cli |
| `~/Library/LaunchAgents/com.arcboxlabs.desktop.daemon.plist` | Daemon (user-level, production) | cli (`abctl _install`) / desktop (SMAppService) |
| `~/Library/LaunchAgents/dev.arcbox.daemon.plist` | Daemon registered by the `curl \| bash` installer | cli (`scripts/install.sh`) |

Labels defined in `common/arcbox-constants/src/paths.rs`, `labels` module:
- `com.arcboxlabs.desktop.daemon`
- `com.arcboxlabs.desktop.helper`
- `dev.arcbox.daemon` (`curl | bash` installer)

The Desktop app registers its daemon through `SMAppService`, which keeps the
plist inside the bundle (`ArcBox.app/Contents/Library/LaunchAgents/`) and
records the job in the Background Task Management database (the Login Items
entry) rather than in `~/Library/LaunchAgents`. Quitting the app unregisters it.

---

## 6.1 Desktop App Per-User Files

Written by macOS on the Desktop app's behalf, keyed by its bundle identifier
(`com.arcboxlabs.desktop`; `com.arcboxlabs.desktop.dev` for the development
app).

| Path | Purpose |
|------|---------|
| `~/Library/Application Support/com.arcboxlabs.desktop/` | App state |
| `~/Library/Preferences/com.arcboxlabs.desktop.plist` | Preferences (`defaults` domain, cached by `cfprefsd`) |
| `~/Library/Caches/com.arcboxlabs.desktop/` | Caches |
| `~/Library/HTTPStorages/com.arcboxlabs.desktop/` | URL session storage |
| `~/Library/Saved Application State/com.arcboxlabs.desktop.savedState/` | Window state |
| `~/Library/Logs/arcbox/` | Daemon stdout/stderr from the `curl \| bash` installer's plist |

---

## 7. Shell Profile Injection Points

`abctl setup install` appends a source line to the user's shell profile.

| Shell | Profile | Injected Content |
|-------|---------|-----------------|
| Zsh | `~/.zprofile` | `source ~/.arcbox/shell/init.zsh` |
| Bash | `~/.bash_profile` | `source ~/.arcbox/shell/init.bash` |
| Fish | `~/.config/fish/config.fish` | `source ~/.arcbox/shell/init.fish` |

---

## 8. App Bundle Layout (Desktop)

When the daemon runs inside the Desktop app, it detects the bundle and seeds
assets to `~/.arcbox/`. Detection logic: `app/arcbox-daemon/src/startup.rs`
(`find_bundle_contents`).

```
ArcBox.app/Contents/
├── Helpers/
│   └── com.arcboxlabs.desktop.daemon     # Daemon binary
├── MacOS/
│   ├── bin/
│   │   ├── abctl                         # CLI binary
│   │   └── arcbox-helper                 # Helper binary
│   └── xbin/                             # Docker CLI tools
├── Resources/
│   ├── assets/{version}/                 # Boot assets (kernel + rootfs)
│   ├── runtime/                          # Runtime binaries (dockerd, etc.)
│   └── bin/
│       └── arcbox-agent                  # Guest agent binary
└── Info.plist
```

---

## 9. Guest VM Paths

These paths exist inside the Linux VM, not on the macOS host. Defined in
`common/arcbox-constants/src/paths.rs` and
`guest/arcbox-agent/src/config.rs`.

### 9.1 VirtioFS Mounts

VirtioFS shares are tiered by `GuestShareRole` ([ADR 0013](adr/0013-guest-share-role-model.md)). Host-side `read_only` enforcement rejects writes with `EROFS` across VZ, HV, and QEMU/vhost-user, and `PassthroughFs` resolves paths via directory-FD `O_NOFOLLOW` to prevent symlink escape.

**System VM (`GuestShareRole::SystemVm`)**:

| Guest Path | Host Equivalent | VirtioFS Tag | Mode | Purpose |
|------------|----------------|--------------|------|---------|
| `/arcbox` | `~/.arcbox/share/system/` | `arcbox` | RW | Isolated System VM share (`bin/`, `boot/`, `runtime/`, `config/`, `tls/`, `log/`, `storage/`) |
| `/Users` | `/Users` | `users` | RW | macOS home directory passthrough |
| `/private` | guest read-only `tmpfs` | — | RO | Host-mount container for decomposed `/private` sub-shares |
| `/private/tmp` | `/private/tmp` | `private-tmp` | RW | macOS `/tmp` target |
| `/private/var/folders` | `/private/var/folders` | `private-var-folders` | RW | macOS per-user temporary directories |
| `/private/etc` | `/private/etc` | `private-etc` | RO | macOS `/etc` target (read-only) |

**Distro machines (`GuestShareRole::DistroMachine`) & Storage recovery (`GuestShareRole::StorageRecovery`)**:

| Guest Path | Host Equivalent | VirtioFS Tag | Mode | Purpose |
|------------|----------------|--------------|------|---------|
| `/arcbox` | `~/.arcbox/share/agent/` | `arcbox` | RO | `bin/arcbox-agent` only; no implicit `/Users` or `/private` shares |
| user mounts | `-m host:guest[:ro\|:rw]` | `mount-<n>` | RO/RW | Distro machines only; explicit user mounts |

Ordinary Docker container bind mounts and `local` bind volumes are validated host-side by `MountPolicy` (`app/arcbox-docker/src/host_path/guard.rs`), which rejects guest `/arcbox`, host `<data_dir>` / `~/.arcbox`, `~/.config/arcbox` (`$XDG_CONFIG_HOME/arcbox`), and guest `/proc/<pid>/{root,cwd,fd,map_files}` or `/dev/fd` magic links.

Tags defined in `common/arcbox-constants/src/virtiofs.rs`.

### 9.2 Guest-Internal Paths

| Path | Purpose | Creator |
|------|---------|---------|
| `/var/lib/docker` | dockerd data (Btrfs `@docker` subvolume) | agent |
| `/var/lib/containerd` | containerd data (Btrfs `@containerd` subvolume) | agent |
| `/var/run/docker.sock` | dockerd API socket | agent (dockerd) |
| `/run/containerd/containerd.sock` | containerd gRPC socket | agent (containerd) |
| `/run/arcbox/data` | Btrfs temporary mount point | agent |
| `/run/arcbox/data/runtime/{generation}` | Verified runtime generation persisted on Btrfs | agent |
| `/run/arcbox/runtime` | Stable symlink to the active Btrfs runtime generation | agent |
| `/run/arcbox/vmm.sock` | Guest VMM gRPC socket | agent |
| `/var/lib/arcbox/sandbox` | Persistent Btrfs `@sandboxes` subvolume | agent |
| `/var/lib/arcbox/sandbox/sandboxes` | Firecracker runtime files and crash-cleanup journals | agent |
| `/var/lib/arcbox/sandbox/sandbox-records` | Durable Sandbox lifecycle records | agent |
| `/var/lib/arcbox/sandbox/snapshots` | Sandbox checkpoint catalog and data | agent |
| `/var/lib/arcbox/sandbox/cow` | Sandbox dm-snapshot CoW files | agent |
| `/var/lib/arcbox/sandbox/template-catalog` | Template catalog metadata, one JSON per template name (artifacts live in the rootfs cache / snapshot catalog) | agent |
| `/var/lib/arcbox/sandbox/jail` | Backing directory for Firecracker jailer chroots on the dev-allowing `@sandboxes` Btrfs subvolume (same `vfsmount` as `snapshots/`, enabling zero-copy hard links) | agent |
| `/var/lib/arcbox/sandbox/rootfs.ext4` | Default sandbox rootfs (busybox + vm-agent, auto-built) | agent |
| `/var/lib/arcbox/sandbox/rootfs-<layer>-<agent>.ext4` | Converted image rootfs cache, keyed on the source layer and the injected `vm-agent`; superseded entries are swept on the next conversion unless a snapshot still needs them as its dm-snapshot origin | agent |
| `/var/jail` | Symlink → `/var/lib/arcbox/sandbox/jail` on the dev-allowing `@sandboxes` Btrfs subvolume. Enables zero-copy hard links from `/var/lib/arcbox/sandbox/snapshots/` (avoiding cross-mount `EXDEV` copies) while keeping `AF_UNIX` `sun_path` within the 108-byte limit (short base preserves 52 bytes of `id_budget` for sandbox IDs) | agent |
| `/run/arcbox/runtime/bin/{firecracker,jailer}` | Firecracker binaries in the active Btrfs runtime generation | agent |
| `/run/arcbox/runtime/kernel/vmlinux` | Sandbox guest kernel in the active Btrfs runtime generation | agent |
| `/arcbox/bin/vm-agent` | Sandbox init binary, staged next to `arcbox-agent` (via VirtioFS) | host daemon |
| `/etc/arcbox/vmm.toml` | Optional guest VMM config override (not shipped; built-in defaults apply) | admin (manual) |

Sandbox lifecycle metadata survives an `arcbox-agent` restart. Live
Firecracker processes are not re-adopted yet: startup first tears down their
runtime resources, then exposes the affected Sandbox as `Failed`. Create and
Restore share the same durable lifecycle and request-replay model; TTL timers
remain process-local in this first persistence phase. Restore requires jailer
isolation; direct mode is rejected because Firecracker snapshots embed shared
origin paths that cannot safely support concurrent clones.

Create and Restore retries are durable only when the caller supplies `id`.
An empty ID asks the agent to generate a fresh UUID and is intentionally not
retry-idempotent; clients that may retry must generate and retain the ID before
the first call. Remove is intentionally different in this phase: a request
deletes whichever generation owns the ID when it executes, because the public
Remove API does not yet carry an expected generation or idempotency key.

An in-place agent upgrade that still has legacy
`/var/lib/arcbox/sandboxes/*` runtime directories is rejected until the guest restarts,
so the new persistent namespace cannot collide with an old live runtime.

---

## 10. Legacy Paths

These paths are no longer created by current versions but may exist from
older installations. They can be safely deleted.

| Path | Purpose | Status |
|------|---------|--------|
| `/tmp/arcbox-daemon.stdout.log` | Daemon stdout (old Desktop plist) | Legacy — daemon now writes `~/.arcbox/log/daemon.log` |
| `/tmp/arcbox-daemon.stderr.log` | Daemon stderr (old Desktop plist) | Legacy |
| `~/.arcbox/log/daemon.stdout.log` | Old CLI `daemon start` stdout | Legacy |
| `~/.arcbox/log/daemon.stderr.log` | Old CLI `daemon start` stderr | Legacy |
| `~/.arcbox/log/daemon.err` | Old `arcbox install` plist stderr | Legacy |
| `~/ArcBox` as an NFS mount | The guest's Docker data, mounted at the root itself before ADR 0003 (2026-10-04) | Legacy — the daemon force-unmounts it at startup and mounts at `~/ArcBox/docker` |
| `~/ArcBoxMachines/<name>` | Machine root mounts before ADR 0003 | Legacy — the daemon unmounts them and removes the empty directory at startup; `abctl uninstall` does the same |

---

## 11. Uninstall

`abctl uninstall` removes ArcBox state except the retained paths listed below. Run it as
yourself, not under `sudo`: the Docker context, shell profile, kubeconfig and
keychain trust are the user's, and the command asks for `sudo` itself, once,
for the privileged paths. It prints what it found before asking to continue,
then reports each step as `done`, `skipped (why)` or `FAILED: why`, and exits
non-zero when any step failed. `--keep-data` keeps `~/.arcbox/data`
(containers, images, volumes, machines); `--yes` skips the prompt.

CA cleanup holds the profile operation lock until both trust revocation and Keychain identity deletion finish. The removal plan includes the lock directory created during cleanup, including when the profile directory was absent.

```bash
abctl uninstall                 # remove ArcBox state
abctl uninstall --keep-data     # keep ~/.arcbox/data for a reinstall
brew uninstall --cask arcbox    # when the app came from Homebrew
```

With Homebrew, run `abctl uninstall` first and `brew uninstall --cask arcbox`
second: the cask's `abctl` link points into the app, and the command leaves
the app bundle to Homebrew (removing it first would make the cask uninstall
fail on the missing app). `brew uninstall --zap` is then redundant.

What the command does, in order:

1. Quits the Desktop app (its termination handler unregisters the daemon's
   Login Items entry), then stops the daemon: through `launchctl bootout` when
   launchd manages it, otherwise through the PID in `~/.arcbox/run/daemon.lock`.
   The daemon stops its own System VM; no other process is killed by name.
2. Revokes Admin and legacy User trust in the selected profile's CA, then
   deletes its Keychain identity. A failure stops cleanup and preserves the
   helper and data for a retry. Unregisters the helper LaunchDaemon, then unmounts whatever a daemon
   left under `~/ArcBox` — the Docker export at `docker/`, machine roots
   under `machines/`, or the export an older daemon mounted at `~/ArcBox`
   itself — and under `~/ArcBoxMachines`, removing the directories that
   are then empty. The daemon is already stopped, so the unmounts are
   forced; a mount of another shape or a directory with your files stays.
3. Removes the Docker context (restoring the previous current context), the
   shell integration (section 1.6, 1.7, 1.8, 7, and the Docker CLI plugin
   registration in section 5), the kubectl integration, the `~/.ssh/config`
   Include.
4. Removes ArcBox-owned paths in sections 3, 4, 4.1, 6 and 6.1 except the shared helper installation lock. Then removes `~/.arcbox` (or all of it but `data/`) and `/Applications/ArcBox.app` unless Homebrew installed the app.

Ownership is checked before anything privileged is removed, with the rules
the helper applies when it creates them: a `/usr/local/bin` link must point
into an ArcBox bundle, `/var/run/docker.sock` into `~/.arcbox`, and
`/etc/resolver/arcbox.local` must carry the ArcBox marker. Another tool's
files are left alone and never listed.

Not removed: `~/.config/arcbox/config.toml` and `/etc/arcbox/config.toml`
(section 2), which the user wrote.

The root-owned `/var/run/arcbox-helper-install.lock` also remains until reboot. Uninstall must not unlink the lock: an active installer and subsequent installers must use the same inode. The installer stores no PID or user data in the lock. The per-profile `tls/operation.lock` is removed after CA cleanup; the shared installation lock is retained.

The list in this document is the contract behind the command
(`app/arcbox-cli/src/commands/uninstall/inventory.rs`). A new path ArcBox
writes goes into both.

---

## Component Responsibility Matrix

| Component | Paths Managed |
|-----------|--------------|
| **daemon** | `~/.arcbox/{run,log,data,boot,runtime,share,ssh}/`, sockets (`0600` in `0700` `run/`), PID, boot asset download, bundle seeding, `~/ArcBox/` and the mounts under it |
| **cli** (`abctl`) | `~/.arcbox/{bin,shell,completions}/`, Docker context, LaunchAgent registration, shell profile injection, the opt-in `~/.ssh/config` Include |
| **helper** (root) | `/etc/resolver/`, `/usr/local/bin/` symlinks, `/var/run/docker.sock` symlink |
| **desktop** | SMAppService LaunchAgent registration, `~/.arcbox/run/` directory creation, helper install trigger |
| **agent** (guest) | `/arcbox/` transport mount, `/run/arcbox/data/runtime/`, `/var/lib/{docker,containerd}/`, guest sockets, Btrfs subvolumes |
| **launchd** | `/var/run/arcbox-helper.sock` (socket-activation), helper service lifecycle |
