# 2026-12-29 — `IcmpProxy` drops non-Echo frames before `EINVAL`, `PingRequest` skips sub-second `clock_settime` IPIs, and steady-state log noise is silenced

- Type: incident + change
- Area: `arcbox-proxy` (`egress/icmp`), `arcbox-constants` (`wire`), `arcbox-agent` (`agent`, `docker_events`), `arcbox-core` (`runtime`, `host_network/snapshot`), `splicetcp` (`tcp_bridge/promotion`), `arcbox-fs` (`dispatcher`)
- Commits / PRs: this change
- Related: [2026-10-08 HV CPU accounting experiment](../experiments/2026-10-08-hv-cpu-accounting-and-colima.md)

## Problem or trigger

On an Apple M4 Mac (`macOS 27.2.1`, 10C, 32 GiB RAM) running `arcbox-daemon`
(`--foreground --no-mount-nfs --dns-port 0 --ssh-port 0 --kubernetes-port 0`)
for `27.5` hours under a `k3s` + `13+` container + frequent short-lived
`docker run --rm` workload, `daemon.log` rotated 10 MiB every ~2–2.5 hours and
periodic guest handshakes triggered unnecessary kernel clock steps:

1. **Unthrottled `ICMP proxy: sendto ... Invalid argument (os error 22)` warnings**:
   - Short-lived containers closing UDP sockets caused the guest kernel to emit
     ICMP Destination Unreachable (Type 3, Code 3) toward external peers.
   - Unprivileged macOS `SOCK_DGRAM + IPPROTO_ICMP` sockets only accept
     `ICMP_ECHO` (`type == 8, code == 0`) and reject Type 3 `sendto` calls with
     `EINVAL (os error 22)`, which `IcmpProxy` logged at `WARN` with no rate
     limit.
2. **Periodic `PingRequest` `clock_settime` IPIs and console log floods**:
   - Every 2 s host connection handshake (`PingRequest`) unconditionally called
     `clock_settime(CLOCK_REALTIME)` in `arcbox-agent` (stepping sub-second time
     backwards on integer-second truncation and broadcasting Linux
     `clock_was_set() -> on_each_cpu()` IPIs across all vCPUs) and emitted
     `INFO` lines to both `hvc0` (`guest_console`) and `agent.log` (VirtioFS).
3. **Steady-state routine `INFO`/`WARN` log noise**:
   - `Fast path: promoted` TCP promotions, per-connection `Docker API proxy`
     lifecycle logs, routine peer-closed RPC `Broken pipe` teardowns,
     underscore auto-generated container DNS rejections (e.g. `sad_engelbart`)
     re-logged every 10 s on snapshot commits, and Linux FUSE `Ioctl (39) ->
     ENOSYS` probes all logged at `INFO`/`WARN`.

## What was done

- **Stateless ICMP Echo Request filter and `sendto` warning cooldown (`arcbox-proxy`)**:
  - Added `parse_echo_request` validating Ethernet IPv4 framing, IPv4 version /
    protocol (`1`) / `IHL >= 20`, unfragmented `flags_fragment`
    (`(frag_field & 0x3FFF) == 0`, rejecting both `MF` initial fragments and
    trailing fragments), `ip.total_length` bounds (trimming Ethernet trailer
    padding), non-unspecified destination IP, and `type == 8 && code == 0`
    before opening a host ICMP socket. Non-Echo guest ICMP packets (such as
    Type 3 Port Unreachable) are dropped at `TRACE`.
  - Added `SendWarnThrottle` (60 s per-errno cooldown) for genuine `sendto`
    failures and guarded reply frame construction against `> u16::MAX` IPv4
    lengths.
- **Periodic `PingRequest` clock-sync tolerance (`arcbox-constants`, `arcbox-agent`)**:
  - Added `MessageType::PingRequest` to `MessageType::is_periodic_poll()`.
  - Updated `sync_clock_from_host` to read `clock_gettime(CLOCK_REALTIME)` first
    and skip `clock_settime` when `clock_within_host_tolerance` (`abs_diff <= 1`
    second), preserving cold-boot (ABX-416) and host-sleep resync while avoiding
    periodic sub-second clock steps and cross-vCPU IPIs.
- **Steady-state routine log demotions (`arcbox-core`, `arcbox-agent`, `splicetcp`, `arcbox-fs`)**:
  - Demoted `Fast path: promoted` (`splicetcp`), `run_docker_api_proxy`
    per-connection lifecycle logs, and routine peer-closed RPC errors
    (`is_peer_closed_error`) in `arcbox-agent` to `DEBUG`.
  - Demoted underscore container-name DNS rejections (`container name ...` when
    `container.name.contains('_')`) to `DEBUG`, suppressed duplicate warnings on
    unchanged `HostNetworkSnapshot::commit` passes and `docker_events` syncs,
    and demoted FUSE `FuseOpcode::Ioctl` `ENOSYS` logs to `DEBUG`.

## Evidence

Validation gates and regression tests:

- `cargo fmt --check` and `cargo xtask check-layers`: clean.
- `cargo clippy --no-deps --lib --bins --tests -p arcbox-proxy -p arcbox-constants -p arcbox-fs -p arcbox-core -- -D warnings`
  and `cargo clippy --no-deps --lib -p splicetcp -- -D warnings`: zero warnings.
- Unit and integration tests:
  - `arcbox-proxy` (40 passed): validates ICMP Echo Request loopback round-trip
    identifier restoration, Type 3 Port Unreachable rejection, `MF` / non-zero
    fragment rejection, Ethernet padding stripping, oversized reply guard, and
    60 s per-errno `SendWarnThrottle`.
  - `arcbox-constants` (13 passed): verifies `PingRequest::is_periodic_poll()`.
  - `arcbox-agent` host target (`--lib --bins`, 104 lib + 259 bin passed):
    includes `clock_tolerance_skips_one_second_truncation_band_without_overflow`.
  - `arcbox-core` `host_network` tests (10 passed): includes
    `underscore_container_names_demote_to_debug_and_unchanged_snapshots_do_not_rewarn`.
  - `splicetcp` (185 passed) and `arcbox-fs` (70 unit + 2 doc-tests passed).

## Follow-ups

- Re-stage both `arcbox-daemon` and the cross-compiled Linux `arcbox-agent`
  (`/arcbox/bin/arcbox-agent`) together when upgrading existing hosts so
  in-guest `PingRequest`, `clock_settime`, and `Docker proxy` changes take
  effect alongside host-side `IcmpProxy`, `host_network`, and FUSE fixes.
