# 2027-01-01 — P0 security hardening (V-01..V-15) and performance optimizations (P-01..P-07)

- Type: change
- Area: workspace-wide (`common/`, `virt/`, `rpc/`, `engine/`, `computer/`, `app/`, `guest/`, `runner/`, `sdk/`)
- Commits / PRs: `674ec04c..cfb7642f` (174 commits across Waves 1–3, plus Wave 4 gate/docs)
- Related: [ADR 0013](../adr/0013-guest-share-role-model.md), [ADR 0014](../adr/0014-sandbox-egress-policy-model.md), [ADR 0015](../adr/0015-host-only-vsock.md), [Data directories](../data-directories.md), [Sandbox API](../sandbox-api.md), [arcbox-helper](../helper.md)

## Problem or trigger

A full-workspace security and performance audit of `master` at `674ec04c` (`v0.11.3-pr785.5`) identified two critical guest-to-host escape chains, one macOS local privilege escalation chain via the root helper, multiple VMM/VirtioFS/network memory-safety and correctness bugs (`V-01`..`V-15`), and seven systemic bottlenecks against the `AGENTS.md` performance targets (`P-01`..`P-07`).

## What was done

### P0 security and reliability hardening (`V-01`..`V-15`)

- **V-01 — Host-only vsock authentication and Distro NFSv3 isolation** ([ADR 0015](../adr/0015-host-only-vsock.md)):
  - `guest/arcbox-agent`: added `accept_host_only` enforcing `peer.cid() == VMADDR_CID_HOST (2)` on every host-exclusive vsock listener (port `1024` agent RPC, port `2375` Docker API proxy, port `16443` Kubernetes API proxy, port `2049` NFSv4 relay, SSH auth relay, and CA signing listener); gated diagnostic `KillAgentRequest` and `MmapReadFileRequest` behind `#[cfg(test)]`.
  - `guest/arcbox-agent` (`machine_export`): removed the unauthenticated `127.0.0.1:0` NFSv3 listener, bound directly to `<bridge_ip>:0` with top-of-`INPUT` `iptables` rules admitting only the host's bridge IPv4 peer(s), and blocked symlink traversal into `/arcbox` in the export VFS.
- **V-02 — Role-tiered VirtioFS shares, Docker bind-mount guard, and binary SHA-256 pinning** ([ADR 0013](../adr/0013-guest-share-role-model.md)):
  - `common/arcbox-constants`, `engine/arcbox-engine`, `app/arcbox-core`, `app/arcbox-daemon`, `guest/arcbox-agent`: introduced `GuestShareRole` (`SystemVm`, `DistroMachine`, `StorageRecovery`); isolated guest share roots under `<data_dir>/share/system/` (independent CoW/copied inodes, excluding host `bin/`, `runtime/bin/`, `shell/`, `completions/`, `ssh/`, `machines/`, and `data/docker*.img`) and read-only `<data_dir>/share/agent/` (only `bin/arcbox-agent`); decomposed System VM `/private` into `private-tmp` (RW), `private-var-folders` (RW), and `private-etc` (RO) over a read-only `tmpfs`; removed implicit `/Users` and `/private` shares from Distro machines and recovery VMs.
  - `common/arcbox-logging`, `guest/arcbox-agent`: added `SizeRotatingWriter::try_new` and console (`/dev/hvc1`) logging fallback when `/arcbox` is mounted read-only.
  - `app/arcbox-cli`: extended `abctl machine create -m` (`parse_mount`) to parse `:ro` and `:rw` modes.
  - `app/arcbox-docker`: split `host_path` into a module directory and added `MountPolicy` rejecting container bind mounts and `local` bind volumes targeting `/arcbox`, `<data_dir>` / `~/.arcbox`, `~/.config/arcbox` (`$XDG_CONFIG_HOME/arcbox`), or guest `/proc/<pid>/{root,cwd,fd,map_files}` and `/dev/fd` magic links.
  - `app/arcbox-docker-tools`: pinned extracted binary SHA-256 hashes in the lockfile/registry, verified on-disk and bundle binaries against pinned digests, and staged extraction/replacement atomically.
- **V-03 — `PassthroughFs` symlink-escape prevention and host-side `read_only` enforcement**:
  - `virt/arcbox-fs`, `virt/arcbox-vmm`, `virt/arcbox-vhost-user`: propagated `read_only` to HV and QEMU/vhost-user `FuseDispatcher` instances, returning `EROFS` on all write/metadata-mutating opcodes, writable opens, and writable DAX mappings.
  - `virt/arcbox-fs`: anchored `PassthroughFs` to a share root directory FD and migrated lookup, open, directory creation/removal/rename, `getattr`/`setattr`, `readlink`, `xattr`, `statfs`, `access`, and `readdirplus` to directory-FD `openat(O_NOFOLLOW)` / `O_SYMLINK` / `XATTR_NOFOLLOW` operations; verified DAX mapping `(st_dev, st_ino)` against the opened FD; fixed cascading descendant path updates on directory rename.
- **V-04 — `arcbox-helper` privilege escalation closure and private socket permissions**:
  - `app/arcbox-helper`: enforced `SecStaticCodeCheckValidity` (Team ID `422ACSY6Y5`) on `cli_link` binary targets with inode re-verification; verified `socket_link` target ownership under `peer.uid()`'s home directory via `getpwuid_r`; removed the `LOCAL_PEERPID` fallback in release builds so `LOCAL_PEERTOKEN` audit tokens are mandatory; serialized `/etc/hosts` updates with a mutex and `arcbox-atomic-file`; tightened manual non-root socket permissions (`0600` socket, `0700` created parent).
  - `app/arcbox-core`, `app/arcbox-daemon`, `app/arcbox-docker`, `virt/arcbox-hv-driver`: enforced `0700` on private runtime directories (tightening only newly created parents or the runtime dir) and `0600` on user-owned Unix sockets (`arcbox.sock`, `docker.sock`, HV VMM sockets).
- **V-05 — Sandbox outbound egress isolation across all three backends** ([ADR 0014](../adr/0014-sandbox-egress-policy-model.md)):
  - `common/arcbox-proxy`, `common/splicetcp`, `virt/arcbox-net`, `virt/arcbox-host-net`, `virt/arcbox-hv-driver`, `virt/arcbox-vmm`: added `EgressPolicy` (`Permissive`, `SandboxRestricted`, `Disabled`), defaulting host sandboxes to `SandboxRestricted` while keeping `Permissive` (with direct loopback/unspecified drops) for System VM and Distro machines.
  - `virt/arcbox-tap-net`, `guest/arcbox-agent`: installed `ARCBOX-SANDBOX-INPUT`, `ARCBOX-SANDBOX-EGRESS`, and `ARCBOX-SANDBOX-ALLOW` netfilter chains, disabled IPv6 on sandbox TAPs, swept stale tagged per-TAP rules across agent restarts, and refused internal DNS discovery from nested sandbox peers.
  - `rpc/arcbox-protocol`, `computer/arcbox-computer-runtime`, `computer/arcbox-sandbox-service`, `app/arcbox-host-sandbox`, `app/arcbox-cli`, `sdk/{rust,python,typescript}`: added additive `NetworkSpec` and `TemplateDefaults` fields (`allow_host_ports`, `allow_host`, `allow_local_network`), rejected allow flags under `NETWORK_MODE_NONE` and on sandbox restore/reused `abctl claude` sessions, and wired lifecycle hooks on VZ, HV, and nested Firecracker.
- **V-06 — HV VMM memory safety, teardown UAFs, and VirtIO descriptor bounds**:
  - `virt/arcbox-virtio-core`, `virt/arcbox-virtio-blk`, `virt/arcbox-virtio-net`, `virt/arcbox-virtio-vsock`, `virt/arcbox-virtio-balloon`, `virt/arcbox-vmm`: migrated `VirtioDevice::process_queue` and block ring parsing to `&GuestMemWriter` (eliminating concurrent whole-RAM `&mut [u8]` aliasing); guarded `SplitQueue` against zero size and overflow with `checked_add`; enforced per-chain byte limits on net, vsock, and balloon queues; implemented `Drop` on `HvMachine` and cleared `guest_ram_base` before unmapping on stop/error; fixed `HvDriver` VmHandle clean teardown.
- **V-07 — HV `VirtioFs` Queue 0 hiprio handling, macOS `fallocate`, and `forget` refcounting**:
  - `virt/arcbox-virtio-fs`, `virt/arcbox-fs`: consumed and returned Queue 0 (`VQ_HIPRIO`) descriptors, tracked independent per-queue `last_avail_idx` cursors, implemented `FUSE_BATCH_FORGET`, enabled `EVENT_IDX`, fixed macOS `fallocate` overflow/truncation (respecting `FALLOC_FL_KEEP_SIZE` and never shrinking files), and fixed `forget` to saturating-subtract `nlookup` atomically under double-checked write-lock removal.
- **V-08 — Sandbox snapshot entropy reseed**:
  - `virt/arcbox-vm-proto`, `computer/arcbox-computer-runtime`, `virt/arcbox-vm-agent`: enabled `VirtioRng` (`entropy: true`) on sandboxes, extended `MSG_CLOCK_SYNC` with 32 bytes of host CSPRNG entropy (44-byte payload), and reseeded the guest kernel CRNG (`RNDADDENTROPY` + `RNDRESEEDCRNG`) on restore, failing readiness if reseed fails.
- **V-09 — Snapshot ID/path containment and 64 KiB streaming sandbox file RPC**:
  - `engine/arcbox-snapshot`, `computer/arcbox-computer-runtime`: enforced strict `[A-Za-z0-9_.-]+` (no leading dot) snapshot ID validation and catalog-root containment for `vmstate_path` across catalog operations and template promotion.
  - `virt/arcbox-vm-proto`, `virt/arcbox-vm-agent`, `computer/arcbox-computer-runtime`, `computer/arcbox-sandbox-service`: replaced whole-file buffering in PID 1 `vm-agent` and `sandbox-service` with `fstat` regular-file checks, 64 KiB streaming reads/writes, and mode-preserving atomic replacement.
- **V-10 — DNS intercept IPv4 header and UDP length validation**:
  - `virt/arcbox-net`: validated IPv4 `ihl >= 20` and sliced intercepted DNS payloads by `udp_len` before forwarding, blocking malformed-frame panics and Ethernet tail-padding `FORMERR`s.
- **V-11 — FakeIP and proxy hostname validation and handshake timeouts**:
  - `common/arcbox-fakeip`, `common/arcbox-proxy`: enforced RFC 1123 hostname characters (`<= 253` bytes), bounded LRU resolution logs, rejected IPv6-embedded gateway and non-canonical IPv4 proxy targets, and enforced a 10 s proxy handshake timeout.
- **V-12 — HV inline TCP half-close support**:
  - `common/splicetcp`: fixed `inline_owned` fast-path handling of guest `FIN` to issue `Shutdown::Write` and `ACK` while draining upstream response data until upstream EOF before sending `FIN`.
- **V-13 — TypeScript and Python E2B SDK git hardening and option propagation**:
  - `sdk/typescript`, `sdk/python`: rejected `-`-prefixed git arguments and inserted `--` separators against option injection; propagated connection options, custom headers, and debug flags across `sdk/typescript` E2B helpers.
- **V-14 — VZ Swift shim `CLOEXEC` and serial-queue lifecycle atomicity**:
  - `virt/arcbox-vz`: replaced `dup` with `F_DUPFD_CLOEXEC` for vsock FDs, pinned `VZVirtualMachine` box creation/destruction to its serial queue, and merged state validation and lifecycle operations into single `queue.sync` closures.
- **V-15 — Conntrack/UDP bounds, `blk_worker` bounds, body/archive caps, actor atomicity, and runner hardening**:
  - `common/arcbox-proxy`, `common/arcbox-conntrack`: dropped fragmented outbound UDP frames, bounded UDP flow tables with LRU eviction, enforced conntrack capacity eviction, and activated `mark_reply_seen`.
  - `virt/arcbox-vmm`: split `blk_worker` into a module directory, enforced `Option<u64>` status GPAs, `checked_add`, single-descriptor status stripping, and `IOV_MAX` chunking.
  - `app/arcbox-docker`, `engine/arcbox-engine`: enforced request body byte caps on buffered Docker handlers and decompression/sparse-map byte caps on `.tar.zst` machine archives.
  - `engine/arcbox-engine`, `app/arcbox-core`: added atomic `ReconfigureAndRestart` to the VM lifecycle actor to serialize System VM backend switch and resize.
  - `runner/arcbox-runner-agent`: validated update versions, enforced download timeouts and macOS `codesign` verification on self-updates, gated legacy macOS guest SSH fallback with guest IP validation, and propagated invalid `job_id` rejections.

### Performance optimizations (`P-01`..`P-07`)

> Note: Quantified host/guest performance deltas below are **expected** design targets from the pre-implementation audit unless explicitly verified by a separate benchmark run; real-machine timing and memory numbers belong in `docs/benchmarks/`.

- **P-01 — Container CA injection deduplication and guest-side RPC**: `rpc/arcbox-protocol`, `common/arcbox-constants`, `engine/arcbox-engine`, `guest/arcbox-agent`, `app/arcbox-docker` — added `InjectContainerCa` guest-local OverlayFS reconciler RPC and container CA fingerprint caching (scoped to create + first start), eliminating redundant multi-round `/archive` overlay mounts (expected 50–200+ ms faster `docker run`).
- **P-02 — In-memory snapshot catalog index and streaming SHA-256**: `engine/arcbox-snapshot`, `common/arcbox-asset`, `engine/arcbox-image` — added `RwLock` snapshot metadata cache with `lstat` stamp revalidation (expected sub-microsecond metadata lookups) and streaming SHA-256 verification with shared `reqwest::Client` reuse.
- **P-03 — Lazy zero-page two-tier `PacketPool`**: `common/arcbox-datapath`, `common/splicetcp`, `virt/arcbox-net`, `virt/arcbox-host-net`, `virt/arcbox-vmm` — backed `PacketPool` with OS lazy zero-page allocation, split 2 KiB regular and 64 KiB TSO pools, and added a compact classifier/pool preset for sandbox VMs (expected ~230–240 MiB lower idle footprint per datapath).
- **P-04 — HV sandbox balloon and async stage-2 page release**: `computer/arcbox-computer-runtime`, `virt/arcbox-vmm` — enabled `balloon: true` by default for HV sandboxes and moved HV balloon stage-2 page release onto a dedicated background worker off vCPU threads.
- **P-05 — 0 Hz idle wakeup elimination**: `virt/arcbox-vmm`, `virt/arcbox-virtio-vsock`, `virt/arcbox-virtio-console`, `virt/arcbox-net`, `guest/arcbox-agent`, `app/arcbox-api`, `app/arcbox-core`, `app/arcbox-daemon` — converted HV `vsock_rx_worker` (100 Hz → 0 Hz) and `console_rx_worker` (4 Hz → 0 Hz) to event-driven kqueue/doorbell blocking; gated idle `datapath_loop` timers (51 Hz → 0 Hz); replaced 2 s `k3s kubectl` subprocess polling with an in-process HTTPS mTLS `ServiceWatcher` and persistent agent connection; switched `web_index` to persistent connection reuse with steady-state backoff; gated `https_access` guest polling to 0 Hz when no observer is active.
- **P-06 — Async VirtioFS, concurrent `pread`/`pwrite`, `O(1)` inode index, and batched `blk_worker`**: `virt/arcbox-vmm`, `virt/arcbox-fs`, `virt/arcbox-virtio-fs` — moved HV `VirtioFs` queue processing off vCPU threads onto async workers with `EVENT_IDX`; downgraded `PassthroughFs` read/write from exclusive `handles.write()` + `seek` to shared `handles.read()` (`Arc<File>`) + `pread`/`pwrite`; added an `O(1)` reverse-indexed `InodeTable`; batched `blk_worker` completions into a single GIC SPI and replaced `FlushBarrier` spin-wait with condvar sleep.
- **P-07 — Batched `VirtioNet` TX, `direct_rx` ACK wakeup, `bridge_net` RX thread, and fast-path DNS**: `virt/arcbox-virtio-net`, `common/splicetcp`, `virt/arcbox-vmm`, `virt/arcbox-net-inject`, `virt/arcbox-net` — added zero-alloc descriptor-chain walking with `sendmsg_x` TX batching and software TCPv4/TCPv6 GSO fallback; wired ACK `Notify` wakeup and raised `HONORED_WINDOW_CAP` to 2 MiB in `splicetcp`; wired HV `bridge_net` to event-driven `RxInjectThread` with TSO; served local and LRU-cached DNS replies inline via `DnsFastPath` without per-query `tokio::spawn`.

## Evidence

- Wave 4 full CI gate pass on macOS Apple Silicon (Rust `1.100.1`):
  - `cargo fmt --check`, `cargo clippy --workspace --exclude arcbox-agent --all-targets -- -D warnings`, feature-matrix Clippy (`--all-features` across `arcbox-computer-runtime`, `arcbox-vmm`, `arcbox-net`, `arcbox-vz-driver`, `arcbox-engine`, `arcbox-core`, `arcbox-docker`, `arcbox-vm-driver`, `arcbox-snapshot`, and `--release` on `arcbox-helper`), `cargo clippy -p arcbox-agent --target aarch64-unknown-linux-musl --all-targets -- -D warnings`.
  - `cargo xtask check-layers`, `xcrun swift-format lint --strict --parallel --recursive virt/arcbox-vz/shim`.
  - `cargo test --workspace --exclude arcbox-agent`, `cargo test -p arcbox-agent --target aarch64-unknown-linux-musl --no-run`, and TypeScript/Python SDK lint, format, typecheck, lockstep, and test suites.
- Real-machine HV and VZ daemon-level e2e and in-guest Linux musl test results are tracked separately in the Wave 4 e2e validation run.

## Follow-ups

- Record measured cold-boot, warm-boot, idle-CPU/memory, VirtioFS, and network throughput regressions in `docs/benchmarks/` after release-signed real-hardware runs.
- Disable `CONFIG_VSOCKETS_LOOPBACK` in `arcboxlabs/kernel` as defense-in-depth alongside host-side `accept_host_only` ([ADR 0015](../adr/0015-host-only-vsock.md)).
