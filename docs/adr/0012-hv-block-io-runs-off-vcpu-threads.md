# ADR 0012: HV block I/O runs off vCPU execution threads

- Status: proposed
- Deciders: ArcBox maintainers
- Commits / PRs: [#791](https://github.com/arcboxlabs/arcbox/pull/791)
- Evidence: [2027-01-01 APFS `st_dev` drift and HV HVC block stall](../logs/2027-01-01-apfs-stdev-drift-and-hv-hvc-blk-stall.md), [Disk reclaim](../disk-reclaim.md), [ADR 0005](0005-storage-recovery-repairs-listed-findings-on-a-copy.md), `storage_recovery` e2e

## Context

On the custom `Hypervisor.framework` backend, `virt/arcbox-vmm/src/vmm/darwin_hv/hvc_blk.rs`
exposed an SMCCC vendor hypercall fast path (`0xC200_0000..=0xC200_0005`) to the
guest kernel's `drivers/arcbox_hvc_blk.c` (`/dev/arcboxhvc*`). Unlike
`blk_worker.rs`, which drains VirtIO queues on dedicated host I/O worker threads,
`hvc_blk.rs` executed blocking host `pread`, `pwrite`, `fsync`, and
`fcntl(F_PUNCHHOLE)` syscalls synchronously on the `hv-vcpu-N` thread inside the
`HypercallHvc` VM-exit handler.

While a vCPU thread is blocked inside an XNU filesystem syscall outside
`hv_vcpu_run`, that guest CPU cannot service virtual timer interrupts, respond
to cross-CPU IPIs, advance RCU grace periods, or observe `hv_vcpus_exit` kicks
during `stop_darwin_hv`. On large fragmented Btrfs `docker.img` volumes
preserved via APFS `clonefile()` during storage recovery (ADR 0005), the first
4 KiB write after mount triggers kernel-side APFS Copy-on-Write extent B-tree
stream unsharing that can block `pwrite` for minutes — wedging the vCPU thread,
cascading into multi-core guest RCU stalls, and preventing clean VM shutdown.

## What was measured

- On a 218.5 GB fragmented Btrfs `docker.img` preserved via APFS `clonefile()`
  on macOS 27.3.1 (Apple Silicon), the first 4 KiB write after mount blocked
  host `pwrite` for **188.2 s** during APFS CoW extent B-tree stream unsharing
  ([incident log](../logs/2027-01-01-apfs-stdev-drift-and-hv-hvc-blk-stall.md)).
- Under `hvc_blk.rs`, that 188.2 s `pwrite` ran synchronously on an `hv-vcpu-N`
  thread, starving guest virtual timers and triggering RCU stalls; routing
  `/dev/vdb` through `blk_worker.rs` confines the stall to in-guest block I/O
  while vCPUs, vsock RPCs, and `hv_vcpus_exit` remain responsive.

## Decision

1. `vcpu_loop.rs` answers `ARCBOX_HVC_PROBE` (`0xC200_0000`) with `0`, keeping
   the guest's `arcbox_hvc_blk` driver inert so no `/dev/arcboxhvc*` block
   device is registered.
2. `HvMachine` leaves `hvc_blk_fds` empty in `setup.rs` so unsolicited
   `ARCBOX_HVC_BLK_*` (`0xC200_0001..=0xC200_0005`) hypercalls fail immediately
   with `-ENODEV` without touching host file descriptors or bypassing
   `blk_worker.rs`'s `FlushBarrier`. Unknown SMCCC function IDs continue falling
   through to `handle_psci` (`PSCI_NOT_SUPPORTED`).
3. Every block device on HV — including the System VM's Btrfs data volume
   (`/dev/vdb`) alongside rootfs (`/dev/vda`) and ext4 metadata (`/dev/vdc`) —
   is served off-vCPU by multi-queue async `VirtioBlock` (`blk_worker.rs`).
4. `hvc_blk.rs` remains in tree as an inactive implementation tested in unit
   tests, and must not be re-enabled at probe time unless all blocking host
   filesystem syscalls are decoupled from `hv-vcpu-N` threads.

## Consequences

- `hv-vcpu-N` threads never block on host storage syscalls; slow APFS CoW
  extent unsharing or `fsync` stalls affect only in-guest block request latency
  while virtual timers, IPIs, RCU grace periods, vsock RPCs, and `hv_vcpus_exit`
  shutdown remain responsive.
- Space reclamation on HV (`discard=async` and `abctl disk compact` / `FITRIM`)
  continues to punch holes on `docker.img` through
  `blk_worker.rs::process_discard`, which already implements 4 KiB-aligned
  `F_PUNCHHOLE`. `docs/disk-reclaim.md` carries an ADR 0012 amendment note
  marking its 2026-09-27 HV HVC rows as historical.
- Any future proposal to re-enable `ARCBOX_HVC_PROBE` must execute all host
  `pread`/`pwrite`/`fsync`/`F_PUNCHHOLE` work off vCPU threads (signaling
  completion via GIC SPI per ADR 0001) and preserve `FlushBarrier` ordering.

## Alternatives considered

- Keep `hvc_blk` enabled for normal boots and disable it only during storage
  recovery: rejected because APFS CoW unsharing happens on the *post-recovery*
  normal System VM boot's first write to the rebound clone, and any host
  snapshot, Time Machine local snapshot, or heavy `fsync` stall can trigger the
  same vCPU hang in steady state.
- Offload `ARCBOX_HVC_BLK_*` hypercalls onto an async worker pool immediately:
  deferred because `drivers/arcbox_hvc_blk.c` currently expects synchronous
  completion in `X0` upon hypercall return, whereas `VirtioBlock`
  (`blk_worker.rs`) already provides multi-queue asynchronous off-vCPU execution
  with `FlushBarrier` and `DISCARD` support today.
