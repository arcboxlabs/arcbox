# 2026-12-29 — HV `rx-inject` skips idle `InlineConn` `readv` scans on channel wakeups, `IcmpProxy` drops non-Echo frames before `EINVAL`, and guest/daemon steady-state log floods are silenced

- Type: incident + change
- Area: `arcbox-net-inject` (`wake`, `inject`), `arcbox-proxy` (`egress/icmp`), `splicetcp` (`tcp_bridge/promotion`), `arcbox-constants` (`wire`), `arcbox-agent` (`agent`, `docker_events`), `arcbox-core` (`runtime`, `host_network/snapshot`), `arcbox-fs` (`dispatcher`)
- Commits / PRs: this change
- Related: [2026-12-24 HV `rx-inject` idle park and log cleanup](2026-12-24-hv-rx-inject-idle-park.md), [2026-10-08 HV CPU accounting experiment](../experiments/2026-10-08-hv-cpu-accounting-and-colima.md), [ADR 0001](../adr/0001-hv-spi-is-the-whole-wake.md)

## Problem or trigger

On an Apple M4 Mac (`macOS 27.2.1`, 10C, 32 GiB RAM) running `arcbox-daemon`
`0.8.12` (`--foreground --no-mount-nfs --dns-port 0 --ssh-port 0 --kubernetes-port 0`)
for `27.5` hours under a `k3s` + `13+` container + frequent short-lived
`docker run --rm` workload (compared against an idle 2-container sibling daemon
on the same host at `4.7–6.1%` CPU):

1. **`14,765/s` `readv -> EAGAIN` scans across idle `InlineConn` sockets (`8.6%` dedicated thread CPU)**:
   - `fs_usage` over a 3 s window recorded `44,295` `readv` calls (`~14,765/s`)
     and `4,643` `kevent` calls (`~1,548/s`) on a single non-vCPU worker thread
     (`rx-inject`, `62:57 user / 37:00 sys` cumulative).
   - Every ~3.3 ms, `rx-inject` swept all 17 established inbound port-forwarded
     TCP connections (`127.0.0.1:25562` and `127.0.0.1:29562`, each appearing as
     paired FDs in `lsof` because `TcpBridge::promote_to_fast_path` retains the
     primary FD for guest→host writes and `try_clone()`s a reader FD for
     `RxInjectThread`), returning `EAGAIN` (`errno 35`) `2,238` times per FD in
     2 seconds.
   - Root cause: `2026-12-24` parked `rx-inject` when the entire VM was quiet,
     but neither tracked per-socket readability nor consumed `kevent`'s ready
     descriptor list. Whenever `k3s` background traffic sent a channel frame
     waking `pipe_rd` (~300–550 Hz), `RxInjectThread` ran an active gather pass
     plus an empty follow-up pass — calling `poll_inline_conns` twice (`34`
     `readv -> EAGAIN` syscalls per wakeup) and re-submitting `nchanges = 17`
     `EV_ADD` entries on every `park_idle` call.

2. **vCPU threads ~85% `sys` time and periodic `PingRequest` `clock_settime` IPIs**:
   - On `Hypervisor.framework`, `hv_vcpu_run` executes guest EL1/EL0 inside an
     XNU kernel trap, so macOS attributes guest execution and in-kernel
     vtimer/GIC handling to host `sys` time (~82–85% `sys` on both the 2-container
     baseline and the `k3s` instance; see
     `docs/experiments/2026-10-08-hv-cpu-accounting-and-colima.md`).
   - However, two host↔agent interactions unnecessarily amplified VM exits and
     guest kernel IPIs: every 2 s host connection handshake (`web_index`
     `PingRequest` + `ListGuestWebServicesRequest`) unconditionally called
     `clock_settime(CLOCK_REALTIME)` in `arcbox-agent` (stepping sub-second time
     backwards and broadcasting Linux `clock_was_set() -> on_each_cpu()` IPIs
     across all 6 vCPUs) and wrote `INFO` lines to both `hvc0` (VirtioConsole)
     and `agent.log` (VirtioFS).

3. **`daemon.log` 10 MiB rotation every ~2–2.5 hours and `ICMP proxy` `EINVAL`**:
   - Short-lived containers closing UDP sockets caused the guest kernel to emit
     ICMP Destination Unreachable (Type 3, Code 3) toward external peers
     (`142.251.41.10`, `142.251.40.99`); unprivileged macOS
     `SOCK_DGRAM + IPPROTO_ICMP` sockets only accept `ICMP_ECHO` (`type == 8,
     code == 0`) and rejected Type 3 `sendto` calls with `EINVAL (os error 22)`
     at `WARN` with no rate limit.
   - `inline conn added`, `Fast path: promoted`, `PingRequest`, `Docker API proxy`
     per-connection lifecycle logs, underscore auto-generated container DNS
     rejections (`sad_engelbart`) re-logged every 10 s on snapshot commits,
     routine peer-closed `PingResponse` `Broken pipe` teardowns, and Linux FUSE
     `Ioctl (39) -> ENOSYS` probes all logged at `INFO`/`WARN`.

## What was done

- **Per-socket readiness tracking and persistent `kqueue` registration (`arcbox-net-inject`)**:
  - Cached `fd -> (token, enabled)` in `InjectWaiter` on macOS so steady-state
    `wait_ready` / `poll_ready` calls pass `nchanges = 0`, while monotonic
    per-connection tokens and `unregister_fd` (`EV_DELETE`) across both
    `prune_inline_conns` and `poll_inline_conns` prevent stale kqueue cache hits
    when the kernel recycles closed descriptor numbers.
  - Added `wait_ready` and non-blocking `poll_ready` (draining multi-batch
    `kevent` results, draining stale wakeup-pipe bytes on non-blocking polls,
    and surfacing `EV_ERROR` descriptors so broken sockets are immediately reaped
    by the read path).
  - Wrapped promoted sockets in `TrackedConn { conn, token, readable }`: once
    `read_vectored` (or `park_idle`'s backpressure `MSG_PEEK`) observes
    `WouldBlock`, `readable` clears to `false` and `poll_inline_conns` skips the
    socket completely (`0` `readv` syscalls) until `wait_ready` or `poll_ready`
    reports that descriptor ready. Demoted `inline conn added` (and
    `splicetcp`'s `Fast path: promoted`) from `INFO` to `DEBUG`.
- **Stateless ICMP Echo Request filter and `sendto` warning cooldown (`arcbox-proxy`)**:
  - Added `parse_echo_request` validating Ethernet IPv4 framing, IPv4 version /
    protocol (`1`) / `IHL >= 20`, unfragmented `flags_fragment`
    (`(frag_field & 0x3FFF) == 0`, rejecting both `MF` initial fragments and
    trailing fragments), `ip.total_length` bounds (trimming Ethernet trailer
    padding), non-unspecified destination IP, and `type == 8 && code == 0`
    before opening a host ICMP socket. Non-Echo guest ICMP packets (such as
    Type 3 Port Unreachable) are dropped at `TRACE`.
  - Added `SendWarnThrottle` (60 s per-errno cooldown) for genuine `sendto`
    failures and guarded reply frame construction against >`u16::MAX` IPv4
    lengths.
- **Periodic `PingRequest` clock-sync tolerance and guest/host log demotions (`arcbox-constants`, `arcbox-agent`, `arcbox-core`, `arcbox-fs`)**:
  - Added `MessageType::PingRequest` to `MessageType::is_periodic_poll()`.
  - Updated `sync_clock_from_host` to read `clock_gettime(CLOCK_REALTIME)` first
    and skip `clock_settime` when `clock_within_host_tolerance` (`abs_diff <= 1`
    second), preserving cold-boot (ABX-416) and host-sleep resync while avoiding
    periodic clock steps and cross-vCPU IPIs.
  - Demoted `run_docker_api_proxy` per-connection logs and routine peer-closed
    RPC errors (`is_peer_closed_error`) in `arcbox-agent` to `DEBUG`.
  - Demoted underscore container-name DNS rejections (`container name ...` when
    `container.name.contains('_')`) to `DEBUG`, suppressed duplicate warnings on
    unchanged `HostNetworkSnapshot::commit` passes, and demoted FUSE
    `FuseOpcode::Ioctl` `ENOSYS` logs to `DEBUG`.

## Evidence

Validation gates and regression tests:

- `cargo fmt --check` and `cargo xtask check-layers`: clean.
- Cross-target static checks:
  - `cargo clippy -p arcbox-agent --target aarch64-unknown-linux-musl --all-targets --no-deps`:
    zero warnings on all changed lines.
  - `cargo clippy --no-deps --lib --bins --tests -p arcbox-net-inject -p arcbox-proxy -p arcbox-constants -p arcbox-fs -- -D warnings`
    and `cargo clippy --no-deps --lib -p splicetcp -- -D warnings`: zero warnings.
- Unit and integration tests:
  - `arcbox-net-inject` (31 passed):
    - `channel_frame_wakeups_do_not_readv_scan_idle_inline_sockets`: 17 promoted
      idle `InlineConn`s across 40 channel-frame wakeup cycles issue **0**
      additional `readv` syscalls (`baseline_readvs == 17` initial handoff
      drains), and writing to socket `#9` issues exactly `+2` `readv` calls
      (payload + `WouldBlock`).
    - `continuous_channel_traffic_still_discovers_newly_readable_inline_socket`:
      30 continuous 50 µs channel frames discover a mid-stream active socket via
      `poll_ready` with `+2` `readv` calls while leaving the idle sibling at `0`.
    - `dead_conn_pruned_inside_poll_inline_conns_unregisters_before_fd_reuse`
      and `recycled_fd_number_with_new_token_re_registers_even_without_unregister`:
      deterministic `dup2` descriptor reuse wakes and delivers payload without
      stale `kqueue` suppression.
    - `backpressured_zero_window_conn_does_not_spin_and_resumes_when_window_opens`
      and `poll_ready_ignores_and_drains_stale_wakeup_pipe_bytes_and_surfaces_bad_fd`.
  - `arcbox-proxy` (40 passed): validates ICMP Echo Request loopback round-trip
    identifier restoration, Type 3 Port Unreachable rejection, `MF` / non-zero
    fragment rejection, Ethernet padding stripping, oversized reply guard, and
    60 s per-errno `SendWarnThrottle`.
  - `arcbox-core` (`underscore_container_names_demote_to_debug_and_unchanged_snapshots_do_not_rewarn`),
    `arcbox-constants` (13 passed), `splicetcp` (185 passed), `arcbox-fs`
    (71 passed), and `arcbox-agent` host target (268 passed, including
    `clock_tolerance_skips_one_second_truncation_band_without_overflow`).

## Follow-ups

- Re-stage both `arcbox-daemon` and the cross-compiled Linux `arcbox-agent`
  (`/arcbox/bin/arcbox-agent`) together when upgrading existing HV hosts so
  in-guest `PingRequest`, `clock_settime`, and `Docker proxy` changes take
  effect alongside host-side `rx-inject` and `IcmpProxy` fixes.
