# 2027-01-01 — Host `st_dev` remount drift heals under lock, and HV retires synchronous HVC block I/O after APFS CoW unshare stalls

- Type: incident + change
- Area: `arcbox-storage` (`lib`, `provision`), `arcbox-vmm` (`darwin_hv::vcpu_loop`, `darwin_hv::setup`, `darwin_hv::hvc_blk`), `arcbox-core` (`runtime::storage_recovery::guest`), `arcbox-agent` (`agent::linux::runtime`)
- Commits / PRs: [#791](https://github.com/arcboxlabs/arcbox/pull/791)
- Related: [#786](https://github.com/arcboxlabs/arcbox/issues/786) (`ABX-551`), [ADR 0005](../adr/0005-storage-recovery-repairs-listed-findings-on-a-copy.md), [ADR 0012](../adr/0012-hv-block-io-runs-off-vcpu-threads.md), [2026-10-20 storage recovery moved pair](2026-10-20-storage-recovery-moved-pair.md), [Disk reclaim](../disk-reclaim.md)

## Problem or trigger

After macOS hosts rebooted or upgraded to macOS 27.3.1 (observed on an Apple Silicon Mac mini with a 218.5 GB Btrfs `docker.img` on HV and reproduced on a sibling Apple Silicon MacBook Air), System VM startup hit two compounding failures:

1. **False `"docker.img was replaced"` recovery holds after APFS remounts (`#786` / `ABX-551`)**:
   - `StorageManifest` records each volume's host file identity as `(device, inode)` (`st_dev`, `st_ino`). macOS APFS assigns `st_dev` dynamically in volume mount order across reboots and OS upgrades (on external APFS volumes as well as the built-in Data volume), changing `st_dev` while both regular image files keep their exact `st_ino` values on the shared host volume and retain their 128-bit Btrfs and ext4 superblock `filesystem_uuid`s.
   - `StorageManifest::verify_images` and `prepare_pair` (`publish_images`) treated any `st_dev` mismatch as a replaced disk, placing the System VM into a storage-recovery hold and requiring `abctl disk recover` (which duplicates the entire `docker.img` pair into `storage-recovery/`).

2. **188.2 s `hv-vcpu-N` hang and post-recovery startup timeout on APFS-cloned Btrfs volumes**:
   - Running `abctl disk recover` preserves `docker.img` via APFS `clonefile()` (`fs::copy` on macOS) before restarting the System VM. On a 218.5 GB fragmented Btrfs `docker.img`, the first 4 KiB write after mount triggered **188.2 s** of kernel-side APFS Copy-on-Write extent B-tree stream unsharing in XNU.
   - On the HV backend, `virt/arcbox-vmm/src/vmm/darwin_hv/hvc_blk.rs` executed synchronous `pread`/`pwrite`/`fsync`/`fcntl(F_PUNCHHOLE)` syscalls directly on the `hv-vcpu-N` thread inside the `HypercallHvc` VM-exit handler. Blocking `pwrite` for 188.2 s pinned the vCPU thread outside `hv_vcpu_run`, starving virtual timer interrupts, cascading into multi-core Linux guest RCU grace-period stalls, and preventing `hv_vcpus_exit` from stopping the VM cleanly.
   - Even with block I/O moved off vCPU threads, a 188.2 s first-write CoW unshare stall exceeded both `storage_recovery::guest::wait_runtime`'s 150 s watch budget and `arcbox-agent`'s fixed 30 s (`containerd`) + 90 s (`dockerd`) poll budgets; moreover, `wait_runtime` ignored the terminal `ReadinessEvent` kind and did not reject `ReadinessKind::RuntimeFailed`.

## What was done

- **Self-heal shared host `st_dev` remount drift under `*.storage.lock` (`arcbox-storage`)**:
  - Updated `StorageManifest::verify_images`, `verify_pair`, and `prepare_pair` (`publish_images`) to accept `st_dev` drift when both regular image files (`FileType::is_file` via `symlink_metadata`, rejecting symlinks) retain their recorded `inode`s, both recorded records shared one host `device` and both current files share one host `device`, both volumes pass `verify_volume` (`filesystem_uuid` or `VolumeState::New` provisioning header), and any lingering `.pending` staging files match their recorded `inode` and current `device`.
  - Added `heal_persisted_manifest` to reload `docker.storage.json` under `*.storage.lock`, verify filenames, `filesystem_uuid`s, and `inode`s, and atomically persist the current `device`. Acquired `*.storage.lock` in `rebind_pair` so recovery rebinds serialize with verifiers and initializers.
- **Retire synchronous HV HVC block probing ([ADR 0012](../adr/0012-hv-block-io-runs-off-vcpu-threads.md), `arcbox-vmm`)**:
  - `vcpu_loop.rs` now answers `ARCBOX_HVC_PROBE` (`0xC200_0000`) with `0` and `setup.rs` leaves `hvc_blk_fds` empty (`-ENODEV` on unsolicited `0xC200_0001..=0xC200_0005` hypercalls; `-EROFS` guard added in `handle_hvc_blk_io`), keeping `drivers/arcbox_hvc_blk.c` inert so all HV disks — including `/dev/vdb` (`docker.img`) — run through multi-queue async `VirtioBlock` (`blk_worker.rs`, preserving `FlushBarrier` and 4 KiB-aligned `F_PUNCHHOLE` `DISCARD`).
- **Enforce post-recovery `RuntimeReady` and scale guest startup poll budgets (`arcbox-core`, `arcbox-agent`)**:
  - Widened `RECOVERY_RUNTIME_READINESS_BUDGET` from `150s` to `600s` in `app/arcbox-core/src/runtime/storage_recovery/guest.rs` and checked `event.kind == ReadinessKind::RuntimeReady` (`ReadinessEventExt::require_runtime_ready`).
  - Added `RuntimeStartBudget::from_watch_timeout` in `guest/arcbox-agent/src/agent/linux/runtime.rs`: watches `<= 150s` and unary `EnsureRuntime` keep the exact `30s` (`containerd`) + `90s` (`dockerd`) baseline, while extended watches (`600s` recovery) share `timeout - 30s` completion headroom (`570s`) across `containerd` and `dockerd` so neither stage aborts mid-unshare before `RuntimeReady` or `RuntimeFailed` is delivered.

## Evidence

- `cargo test -p arcbox-storage` (21 passed): covers atomic `st_dev` drift healing across `verify_pair`, `verify_images`, and `prepare_pair` (`0..=2` staged publication boundaries), tampered `.pending` staging rejection without manifest mutation, split-device / UUID / symlink / copied-inode / mismatched persisted-inode rejection, and 8-thread concurrent `verify_pair` + `prepare_pair` healing.
- `cargo test -p arcbox-vmm --lib` (149 passed) and `cargo check --all-targets --target aarch64-unknown-linux-musl -p arcbox-vmm -p arcbox-storage`: clean across macOS and Linux musl targets.
- `cargo test -p arcbox-core --lib runtime::storage_recovery` (27 passed): verifies the `600s` `u32` wire timeout and `RuntimeFailed` rejection across both async and blocking `AgentClient` transports.
- Guest `arcbox-agent` (`aarch64-unknown-linux-musl`) `runtime_start_budget_preserves_baseline_and_scales_for_recovery_watches`, HV `storage_recovery` e2e, and live upgrade verification on macOS 27.3.1 Apple Silicon hosts (including the 218.5 GB Btrfs host): guest mounts `/dev/vdb` via `VirtioBlock`, stays responsive throughout post-recovery startup, and passes `verify_writes`.

## Follow-ups

- Re-enabling `ARCBOX_HVC_PROBE` on HV would require moving all host filesystem syscalls off `hv-vcpu-N` threads and signaling completion via GIC SPIs while preserving `FlushBarrier` ordering ([ADR 0012](../adr/0012-hv-block-io-runs-off-vcpu-threads.md)).
