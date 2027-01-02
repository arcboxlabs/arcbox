# 2027-01-02 — Host-network reconciler fault isolation, HV VirtioFS DAX SPTM safety, and HV memory reclaim & `1.00×` accounting

- Type: change
- Area: `common/`, `virt/`, `rpc/`, `engine/`, `app/`, `guest/`, `tests/`
- Commits: `70913f38..0327a3ee` (20 commits: Area 2 HV DAX safety `b202bc0d..83089d5c`, Area 1 host-network reconciler `f3367388..8d276f03`, Area 3 HV memory reclaim & `hv_vm_allocate` `053f7ed9..0327a3ee`)
- Related: [2027-01-01 P0 hardening log](2027-01-01-p0-hardening-and-p01-p07.md), [ADR 0013](../adr/0013-guest-share-role-model.md), [HV VMM agent guidance](../../virt/arcbox-vmm/AGENTS.md)

## Problem or trigger

Follow-up resolution of the three Known Issues tracked at the end of the P0 hardening wave (`docs/logs/2027-01-01-p0-hardening-and-p01-p07.md`):

1. **Host-network reconciler single-container `EADDRINUSE` head-of-line blocking (VZ, HV, QEMU)**:
   - A single container whose host port failed to bind aborted `HostNetworkSnapshot::commit`, blocking port publishing for later containers, skipping Step 3 DNS/alias updates globally, looping exited-container teardown every `2 s`, thrashing healthy sibling listeners on partial-port containers, and pinning `host_reconciler` (`returning = true`) at a `2 s` `WARN` spin.
2. **HV VirtioFS DAX `MAP_PRIVATE` + `hv_vm_map` macOS SPTM panic surface (Apple Silicon HV)**:
   - `darwin_hv/setup.rs` wired `HvDaxMapper` and a `128 MiB` `shm_region` to every share (including `/Users`, `/private/*`, and Distro `-m`), and `FuseSession` unconditionally advertised `FUSE_MAP_ALIGNMENT`. Mounting a host-data share with `dax=always` could map host-executed Mach-O pages (`XNU_USER_EXEC`) into Stage-2 and trigger an SPTM host kernel panic.
   - Additionally, `VirtioMmioState::read` returned `0` instead of VirtIO 1.2 `~(u64)0` (`u32::MAX`) on missing `shm_regions`, which would break Linux `vm_get_shm_region` as soon as DAX was disabled on any share.
3. **HV clean file page-cache reclaim stall, passive Docker probe idle starvation, and XNU `2.00×` dual-`pmap` accounting (Apple Silicon HV)**:
   - `VIRTIO_BALLOON_F_REPORTING` returns only high-order buddy `MemFree` (`order >= 9`, `2 MiB`), leaving clean Btrfs/ext4 file page cache pinned indefinitely under zero guest pressure; lightweight read-only Docker polls (`/_ping`, `/version`, `/info`, `/containers/json`) reset `ActivityClass::Active` and starved `VmLifecycleState::Idle`; and plain `mmap(MAP_PRIVATE | MAP_ANON)` guest RAM charged `2.00×` host `ri_phys_footprint` when both host `blk_worker` and guest vCPUs touched pages.

## What was done

### 1. Host-network reconciler fault isolation & exponential backoff (`f3367388..8d276f03`)

- **Differential per-rule sync**: Replaced tear-down-all-and-rebind in `Runtime::sync_port_forwarding_inbound` (`app/arcbox-core/src/runtime.rs`) and added `PortForwarder::reconcile_rules` (`virt/arcbox-net/src/port_forward.rs`) for non-macOS parity. Unchanged live listeners (including ephemeral port `0`) stay untouched; obsolete, changed-destination, and dead (`!has_rule`) listeners are removed before `add_rule`; empty `inbound_rules` entries are pruned.
- **Strict vs reconciled boundary**: Kept `InboundSyncMode::Strict` for direct `docker start` (`HostMutationLease::commit`), `expose_sandbox_port`, `start_port_forwarding_for`, and `apply_kubernetes_load_balancers`, while `HostNetworkSnapshot::commit` uses `InboundSyncMode::Reconcile` so per-binding OS bind errors never abort sibling containers, exited-container teardown, or Step 3 DNS/alias commits.
- **Per-binding exponential backoff & transition logging**: Added `BindBackoffTracker` inside `CommitState` (`app/arcbox-core/src/runtime/host_network/backoff.rs`) with `2s → 4s → 8s → 16s → 30s` schedule, `WARN` only on state transition (`DEBUG` repeat, `INFO` recovery), cross-IP reset when a freed `(host_port, protocol)` is released, obsolete-binding pruning, and automatic reset on VM retirement/shutdown.
- **Deadline-preserving reconciler & startup recovery**: Returned `SnapshotCommit::Committed(SnapshotCommitSummary)` from `HostNetworkSnapshot::commit`; updated `host_reconciler::reconcile_loop` to clear `returning = false` on commit and track an absolute `next_port_retry_at: Option<Instant>` surviving `Running ↔ Idle` notifications without busy-spinning on `Skipped`/`Err`; updated `recovery/container_network.rs` to log degraded conflicts while keeping healthy containers live.

### 2. HV VirtioFS DAX opt-in gating & Mach-O defense-in-depth (`b202bc0d..83089d5c`)

- **Fail-closed FUSE & MMIO transport**: Added `pub dax: bool` (default `false`) to `arcbox_virtio_fs::FsConfig` and `dax_supported` to `FuseSession` (preserved across `reset()`), stopping non-DAX shares and QEMU `arcbox-vhost-user` from advertising `FUSE_MAP_ALIGNMENT`. Fixed `VirtioMmioState::read` (`0x0b0..0x0bc`) to return `u32::MAX` (`~(u64)0`) when an SHM region is absent per VirtIO 1.2 §4.2.2.
- **Per-share opt-in gating**: Added `pub dax: bool` (default `false`) to `SharedDirConfig` across `arcbox-engine` and `arcbox-vmm`; opted in **only** `GuestShareRole::SystemVm`'s allowlisted Linux-only `TAG_ARCBOX` (`share/system`, ADR 0013) and `hv_e2e.rs`'s synthetic `arcbox-dax` fixture. Kept `hv_dax_mappers: Vec<Option<Arc<HvDaxMapper>>>` 1:1 indexed with `config.shared_dirs` and fixed `dax_window_total(0) == 0`.
- **Defense-in-depth Mach-O guard**: Added a seek-preserving `pread(..., 0)` 28-byte header probe in `HvDaxMapper::setup_mapping` (`virt/arcbox-vmm/src/dax.rs`) before locking or mapping, returning `Err(libc::EOPNOTSUPP)` for thin Mach-O (32/64 BE/LE), Fat64 (BE/LE), swapped Fat32, and Fat32 (`0xCAFE_BABE`) with Java `.class` disambiguation (`1..45` unconditional; `45..=1024` `is_known_macho_cputype` + `fat_arch[0]` structural checks).

### 3. HV `1.00×` guest RAM accounting, passive Docker probes, and adaptive reclaim (`053f7ed9..0327a3ee`)

- **`2 MiB` chunked `hv_vm_allocate` guest RAM & `Stage2Refresh`**: Added `hv_vm_allocate`/`hv_vm_deallocate` bindings and `HvRamAllocation` (`virt/arcbox-hv/src/allocation.rs`), backing cold-boot HV RAM with independent `2 MiB` `hv_vm_allocate` chunks remapped into one contiguous `mmap(PROT_NONE)` host VA reservation via `mach_vm_remap(VM_FLAGS_FIXED | VM_FLAGS_OVERWRITE)` + `mach_vm_deallocate(tmp)` (plus page-aligned tail chunk for non-2 MiB multiples). Wrapped via `vm-memory` `MmapRegion::build_raw` (`owned: false`) in `HvGuestMem` (`virt/arcbox-vmm/src/vmm/darwin_hv/hv_ram.rs`), keeping `hv_vm` dropped before `hv_guest_mem` on both normal teardown and early init errors. Updated `Stage2Refresh` (`page_release.rs`) to align inward to whole `2 MiB` chunks strictly relative to `ram_base` on `HvAllocated` VMs while keeping `MmapFixed` for `MAP_PRIVATE` checkpoint restores.
- **Passive read-only Docker metadata probes**: Updated `app/arcbox-docker/src/proxy/activity.rs` to classify `HEAD /_ping` and lightweight `GET` metadata endpoints (`/_ping`, `/version`, `/info`, `/events`, `/containers/json`, `/containers/{id}/{json,top,stats}`, `/containers/{id}/logs?follow=true`, `/images/json`, `/images/{name}/json` including `/` in image refs, `/volumes[/{name}]`, `/networks[/{id}]`) as `PassiveObservation`, keeping heavy reads (`/export`, `/archive`, `/images/*/get`, `/system/df`, one-shot `/logs`) and all mutating methods `Active`.
- **Guest `ReclaimMemory` RPC & boot sysctls**: Added additive unary `ReclaimMemory` (`MessageType 0x001E / 0x101E`, `is_periodic_poll = true`, `AGENT_PROTOCOL_VERSION = 7`, 30 s blocking RPC deadline). Implemented pure planner/parsers (`guest/arcbox-agent/src/memory_reclaim.rs`) and Linux handler (`guest/arcbox-agent/src/agent/linux/memory_reclaim.rs`) on a dedicated thread with 15 s wall budget, multi-signal 250 ms quiescence gate (tolerating missing `CONFIG_PSI`), stepped 256 MiB root `/sys/fs/cgroup/memory.reclaim` with refault/PSI abort, conditional `/proc/sys/vm/compact_memory`, and `DistroMachine`/`StorageRecovery` rejection. Applied best-effort System VM boot sysctls (`vfs_cache_pressure=150`, `dirty_expire_centisecs=500`, `dirty_writeback_centisecs=100`).
- **HV-only adaptive reclaim scheduler**: Added `app/arcbox-daemon/src/memory_reclaim/mod.rs` dynamically gated on `effective_backend() == VmBackend::Hv` and `system_vm_active_ops() == 0`, with a cancellable `10 s` `Idle` settle delay (avoiding collision with `disk_reclaim` `FITRIM`), `5 min` floor, single `Mode::Idle` pass followed by `0 Hz` park, `Running` `Mode::Gentle` `120s → 240s → 480s → 900s` backoff, and silent per-incarnation parking on `Status::Unsupported` or 2 consecutive EOF errors.

## Evidence

Real Apple Silicon hardware verification (`macOS 27.2.1`, `Linux 6.18.38-arcbox`, isolated `/tmp/ab-st-*` data dirs):

### Area 1 — Host-network reconciler (VZ + HV cold restart under port conflict)

| Check | Baseline (`70913f38`) | Post-fix VZ (`8d276f03`) | Post-fix HV (`8d276f03`) |
|---|---|---|---|
| Cold-start recovery | `container networking recovery failed` | Degraded summary; healthy ports live | Degraded summary; healthy ports live |
| Healthy container port (`id > blocked`) | `CLOSED` (HoL blocked) | `OPEN` immediately | `OPEN` immediately |
| Partial-port healthy sibling | Rebound 5× (VZ) / 6× (HV) in 12 s | Bound `1×` total (0 thrash) | Bound `1×` total (0 thrash) |
| Exited `--rm` teardown count | Looped 5× (VZ) / 6× (HV) at ~2.03 s | `1×` across 5 ticks | `1×` across 5 ticks |
| `WARN Failed to bind inbound port` | 5× (VZ) / 6× (HV) per port in 12 s | `1×` `WARN`/port, `4×` `DEBUG` | `1×` `WARN`/port, `4×` `DEBUG` |
| Retry cadence | Fixed ~2.03 s spin | `+2.02s → +4.01s → +8.02s → +16.04s → +30.02s` | `+2.02s → +4.03s → +8.02s → +16.04s → +30.02s` |
| Auto-recovery on blocker release | Required to unblock healthy containers | Conflicting ports recovered on next tick | Conflicting ports recovered on next tick |

### Area 2 — HV VirtioFS DAX safety (synthetic non-Mach-O boundary verification)

| Check | Baseline (`70913f38`) | Post-fix HV (`83089d5c`) |
|---|---|---|
| Reserved DAX IPA (5-share System VM) | `640 MiB` (all 5 shares) | `128 MiB` (`arcbox` `share/system` only; `-512 MiB` IPA) |
| Host-data shares `FUSE_INIT` flags | `0x4010021` (`FUSE_MAP_ALIGNMENT` set) | `0x10021` (`No cache capability`, 0 probe errors) |
| Fresh `-o dax=always` on `private-tmp`/`users` | Succeeded & invoked `FUSE_SETUPMAPPING` | Rejected with `-EINVAL` (`device does not support it`) |
| Normal `private-tmp` read (synthetic ASCII) | `0` `SETUPMAPPING` | `244.0 MB/s` via `FUSE_READ`, `0` `SETUPMAPPING` |
| Mixed DAX/non-DAX `hv_e2e` (`EXTRA_SHARES=1`) | All shares DAX | `256 MiB` (`arcbox`+`arcbox-dax`), `extra0` DAX off, PASS |

### Area 3 — HV `1.00×` accounting & autonomous page-cache reclaim (4 vCPU / 4 GiB HV System VM)

| Metric / Check | Baseline (`70913f38`) | Post-fix (`0327a3ee`) | Delta |
|---|---|---|---|
| Baseline idle `ri_phys_footprint` / `footprint -p` | `1345 MiB` / `537 MB` (`2.50×`) | `855.0 MiB` / `855 MB` (`1.00×`) | `-490 MiB`, exact `1:1` |
| Peak after 2.5 GiB random Btrfs write+read | `6507.2 MiB` / `3126 MB` (`2.00×`) | `3432.3 MiB` / `3432 MB` (`1.00×`) | **`-3.07 GiB` peak** |
| `running → idle` under 15 s passive Docker polls | `0` transitions in 110 s | Entered `Idle` at `51 s` | Starvation eliminated |
| Post-`Idle` autonomous reclaim (`IDLE` pass) | Stalled at `6508.9 MiB` through `+180 s` | Evicted `2954 MiB` (`Cached 3081 → 127 MiB`, `order9+ = 3570 MiB`, `refault_pages = 0`) | Autonomous reclaim |
| Host memory after autonomous reclaim (`ri_phys` / `footprint -p` / `RSS`) | `6508.9 MiB` / `3127 MB` / `~6520 MiB` | `535.8 MiB` / `536 MB` / `802.4 MiB` | **`-5.97 GiB` vs baseline (`-84.4%` vs peak)** |
| 60 s settled idle (`ri_phys`, CPU, reclaim RPCs) | `1345 → 1345 MiB` | `535.8 → 535.9 MiB`, **`0.014%` CPU**, `0` RPCs | `0 Hz` park (`< 0.05%` target) |
| Active busy container across 120 s `Running` window | N/A | `0` cache evictions / `0` thrash | Quiescence guard verified |
| VZ negative check (`IDLE_TIMEOUT=15s`, 35 s) | N/A | `0` daemon `memory_reclaim` logs, `0` agent RPCs | Strict HV-only isolation |
