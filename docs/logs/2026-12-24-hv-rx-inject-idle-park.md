# 2026-12-24 — HV `rx-inject` parks on idle in `kqueue`/`poll`, and steady-state vsock and resolver log noise is silenced

- Type: change
- Area: `arcbox-net-inject` (`wake`, `inject`, `coalesce`), `arcbox-vmm` (`darwin_hv`, `device/net_worker`), `arcbox-virtio-vsock`, `arcbox-daemon` (`resolver_service`)
- Commits / PRs: this change
- Related: [HV wake path benchmark](../benchmarks/hv-wake.md), [2026-09-30 HV wake path experiment](../experiments/2026-09-30-hv-wake-path.md) (finding 7), [ADR 0001](../adr/0001-hv-spi-is-the-whole-wake.md)

## Problem or trigger

After `c3004580` removed redundant `hv_vcpus_exit` kicks from HV I/O workers,
almost all remaining idle CPU on an HV daemon came from the `rx-inject`
thread (`arcbox_net_inject::inject::RxInjectThread`):

- With zero promoted inline TCP flows, `RxInjectThread::run` called
  `rx.recv_timeout(100 µs)` in a continuous loop (~10,000 timed semaphore
  waits per second).
- With one or more promoted fast-path TCP flows (`InlineConn`), even when
  completely idle, `RxInjectThread` polled `readv` on every socket and
  `rx.recv_timeout(100 µs)` on every round, driving host idle wakeups past
  68,000/s.

At the same time, two steady-state log sources filled `daemon.log` on HV:

- Every 2 s guest-agent health ping over HV vsock emitted 9–10 host `INFO`
  records (`allocated connection`, `HV vsock connect`, `OP_RESPONSE`,
  `now Connected`, `vsock Phase 1: N connected fds`, and per-packet
  `Vsock TX: op=...`), producing ~140–144 host `INFO` lines every 30 s at
  idle (~17,000 lines/hour).
- On hosts running without the privileged DNS helper socket
  (`/var/run/arcbox-helper.sock`), `resolver_service` retried every 2 s and
  logged an identical `WARN resolver connection failed` on every attempt.

## What was done

- **Event-driven `rx-inject` idle park (`arcbox-net-inject`, `arcbox-vmm`)**:
  - Added `arcbox_net_inject::wake::{InjectWaker, InjectWaiter, WakeSender, FdWatch, pair}`.
    `InjectWaker` and `InjectWaiter` coordinate through a Dekker-style
    `SeqCst` handshake around `parked: AtomicBool` so the active packet path
    stays syscall-free in userspace (`wake()` writes 1 byte to a non-blocking
    `FD_CLOEXEC` pipe only on the `true -> false` transition, and
    `WakeSender::drop` drops its inner `Sender` before ringing `wake()` so the
    worker observes channel disconnection without a race).
  - `InjectWaiter` multiplexes the wakeup pipe alongside all active
    `InlineConn` TCP sockets using persistent `kqueue` registrations
    (`fd -> (token, enabled)` cached on macOS so steady-state `wait_ready` /
    `poll_ready` calls pass `nchanges = 0`, with monotonic per-connection tokens
    and `unregister_fd` / `EV_DELETE` on prune and close to avoid recycled-fd
    collisions) and `libc::poll` (`POLLIN`) on Linux, with a 5 s safety
    backstop.
  - Each promoted socket is wrapped in `TrackedConn { conn, token, readable }`.
    Once `read_vectored` (or `park_idle`'s backpressure `MSG_PEEK`) observes
    `WouldBlock`, `readable` clears to `false` and `poll_inline_conns` skips
    that socket (`0` `readv` syscalls) until `wait_ready` or non-blocking
    `poll_ready` reports it readable, closed, or errored (`EV_ERROR`). This
    prevents background channel-frame wakeups (e.g. `k3s` / container traffic
    at 300–550 Hz) from sweeping idle `InlineConn` descriptors with redundant
    `readv -> EAGAIN` syscalls (previously measured at `~14,765/s` across 17
    idle port-forwarded connections, ~8.6% CPU on `rx-inject`). Also demoted
    routine `inline conn added` logs from `INFO` to `DEBUG`.
  - Whenever an outer gather round completes with `batch == 0 && packets == 0`
    — both when `inline_conns.is_empty()` and when open `InlineConn` sockets
    are idle — `RxInjectThread` enters `park_idle`. If an `InlineConn` has
    unread kernel bytes temporarily gated on guest TCP receive window or RX
    virtqueue descriptor exhaustion, its `FdWatch` disables readiness
    monitoring and sleeps with bounded `100 µs..20 ms` backoff (`MSG_PEEK`
    probe) so level-triggered readiness never busy-spins.
  - While traffic is active (`batch > 0 || packets > 0`), the adaptive
    `100..800 µs` coalescing gather loop runs unchanged (`parked == false`).
    `CoalescePolicy::observe_idle_sleep(Duration)` decays elevated multi-flow
    windows back to `WINDOW_MIN_US` across idle parks.
  - Wired `WakeSender` into `InjectFrameSink` and `InlineConnSinkAdapter`, and
    wired `waker.wake()` into `NetRxWorkerSlot::take_handle` and `Drop` so VM
    shutdown and checkpoint I/O drain wake `rx-inject` immediately.
- **HV vsock and resolver log cleanup (`arcbox-virtio-vsock`, `arcbox-vmm`, `arcbox-daemon`)**:
  - Demoted per-packet vsock logs (`Vsock TX: op=...`, `OP_RW`,
    `OP_CREDIT_REQUEST`) to `trace!` and per-connection lifecycle logs
    (`HV vsock connect`, `allocated connection`, `removed connection`,
    `now Connected`, `OP_RESPONSE`, `add_host_connection`,
    `vsock Phase 1: N connected fds`) to `debug!`, keeping one-time device
    activation `info!` logs and malformed-packet `warn!` diagnostics intact.
  - Added `resolver_service::retry::RetryState` (`2 s -> 4 s -> 8 s -> 16 s -> 30 s`
    exponential backoff): logs `WARN` once on initial failure or when the
    error text changes, demotes consecutive identical retry failures to
    `DEBUG`, and logs recovery at `INFO` once `ResolverLease` is established
    (and `DEBUG` on expected guest shutdown disconnects).

## Evidence

Host: Apple M5, 32 GB RAM, macOS 27.2.1 (`Darwin 27.2.0` arm64). Isolated HV
System VM (6 vCPUs, 12 GiB RAM, boot assets `0.8.12`, Linux `6.18.38-arcbox`),
release `arcbox-daemon` (`--no-default-features --features gic`, Developer ID
signed), measured back to back in fresh `/tmp/arcbox-hv-bench-*` data
directories after `READY` + 15 s settle:

- **Regime A (0 inline conns)**: no containers or guest network traffic.
- **Regime B (1 open idle `InlineConn`)**: 1 `alpine:latest` container holding
  an established outbound TCP connection to a host loopback listener via
  `10.0.2.1` (`2` established descriptors in the daemon: primary
  `FastPathConn` + cloned `InlineConn` in `RxInjectThread`), verified via
  initial payload echo and then left completely idle.

| Build | Regime | `xtask idle` (30 s CPU%) | `rx-inject` thread 30 s CPU (`ps -M`) | `top` idle wakeups/s (`IDLEW / 5`) | `rx-inject` `sample` (5 s) | Vsock RPC `rpcping.py` p50 / p99 (ms) | 30 s idle vsock `INFO` lines | 1m load |
|---|---|---|---|---|---|---|---|---|
| Pre-fix (`e2ae4367`) | A: 0 inline conns | 4.433% | 1.21 s (4.03%) | 28,956.5/s | `semaphore_timedwait_trap` (`recv_timeout`) | 0.237 / 0.297 | 144 (224 total lines) | 1.68–1.96 |
| Post-fix (this change) | A: 0 inline conns | 1.400% | 0.00 s (0.00%) | 655.5/s | 3321 / 3321 samples parked in `kevent` | 0.182 / 0.307 | 0 (18 total lines) | 1.96–2.37 |
| Pre-fix (`e2ae4367`) | B: 1 idle `InlineConn` | 5.500% | 1.50 s (5.00%) | 68,199.9/s | `semaphore_timedwait_trap` + `readv` poll | 0.233 / 0.313 | 140 (217 total lines) | 2.05–1.82 |
| Post-fix (this change) | B: 1 idle `InlineConn` | 1.733% | 0.00 s (0.00%) | 1,886.7/s | 2790 / 2790 samples parked in `kevent` | 0.177 / 0.259 | 0 (17 total lines) | 2.51–2.34 |

Across the full benchmark lifecycle (~2.5 min per daemon including `alpine`
pull, container startup, and 400 `MachineService/Ping` RPCs), host vsock
packet/connection `INFO` log volume dropped from 3,791 lines to 0.

Validation gates and E2E coverage:

- Unit tests: `arcbox-net-inject` (31 passed, covering 0-conn and idle
  `InlineConn` zero-wakeup park, zero `readv` scans across 17 idle promoted
  sockets during 40 channel-frame wakeup cycles, mid-stream readiness discovery
  under continuous channel traffic via `poll_ready`, deterministic `dup2`
  recycled-fd re-registration, `EV_ERROR`/bad-fd surfacing, frame/socket/EOF/shutdown
  wakeups, level-triggered backpressure suppression, and burst coalescing),
  `arcbox-virtio-vsock` (`steady_state_rpc_round_trip_emits_no_info_logs`),
  and `arcbox-daemon` (`resolver_service::retry` +
  `missing_helper_warns_once_backs_off_and_recovers_when_socket_appears`).
- Isolated HV E2E: `hv_vmm` (`ARCBOX_HV_E2E_NETWORKING=1 ARCBOX_HV_E2E_BOOT_ONLY=1`),
  `virtio_debug`, and `ARCBOX_VM_BACKEND=hv` `boot_assets` (full Docker pull,
  create/run/logs/exec/stop/rm, NFS export read-through, clean daemon exit 0)
  all passed.

## Follow-ups

- `rx-inject` now accounts for 0.00% CPU at idle; the remaining ~1.4–1.7%
  daemon idle CPU and ~655–1,887 wakeups/s come from periodic 2 s daemon
  health/reconcile timers and guest background ticks.
- The remaining 15 `INFO` lines per 30 s idle window in `daemon.log` come from
  the in-VM guest agent printing `Received message type PingRequest` to
  `hvc0` (`guest_console`); demoting `PingRequest` in `arcbox-agent` requires
  a guest agent rebuild in a future boot-asset bump.
