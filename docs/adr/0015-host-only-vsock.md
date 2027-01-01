# ADR 0015: Every host-exclusive guest vsock listener enforces `VMADDR_CID_HOST` via `accept_host_only`

- Status: accepted (2027-01-01)
- Deciders: ArcBox maintainers
- Commits / PRs: `308699b6`, `dd690e6b`, `d98c1c4f`
- Evidence: [2027-01-01 P0 security hardening and P-01..P-07 log](../logs/2027-01-01-p0-hardening-and-p01-p07.md) (item `V-01`)

## Context

The ArcBox Linux guest kernel ships with `CONFIG_VSOCKETS=y` and `CONFIG_VSOCKETS_LOOPBACK=y` and without `net.vsock.ns_mode` namespace isolation, while the default Docker/containerd seccomp profile permits `socket(AF_VSOCK)`. Previously, `arcbox-agent` bound all vsock listeners on `VMADDR_CID_ANY` and checked `peer_cid == VMADDR_CID_HOST (2)` only on four individual RPC handlers (`ReconcileGuestTrust`, `ReconcileHttpsAccess`, `OpenMachineWeb`, `OpenInstanceAuthority`).

As a result, any unprivileged container, Kubernetes pod, or non-root Distro VM user could connect to `VMADDR_CID_LOCAL (1)` on ports `1024` (agent RPC, including `MachineExecRequest` and `DebugExecRequest`), `2375` (unauthenticated Docker API proxy to `/var/run/docker.sock`), `16443` (Kubernetes API proxy), `2049` (root-squashed-off NFSv4 relay), or the SSH auth / CA signing listeners, escalating immediately to VM `root`.

A companion gap existed in Distro `machine_export`, where the root-privileged `nfs3_server` bound `127.0.0.1:0` with no RPC authentication, letting any local unprivileged user inside the Distro VM mount `/` as `root`.

## Decision

1. **Single accept-layer host CID gate (`accept_host_only`)** (`guest/arcbox-agent/src/agent/linux/vsock.rs`):
   - Every host-exclusive vsock listener in `arcbox-agent` must accept connections through `accept_host_only(&mut listener, component)`.
   - `accept_host_only` checks `is_host_cid(peer_addr.cid())` (`peer_cid == VMADDR_CID_HOST`, i.e. `2`). Any connection from any other CID (including `VMADDR_CID_LOCAL == 1`, guest CIDs `>= 3`, `0`, or `VMADDR_CID_ANY`) is logged at `warn` and immediately dropped before any framing, handshake, or proxy work begins.
2. **Complete listener coverage**:
   - The gate is mandatory on all host-exclusive guest vsock ports:
     - Port `1024` (`AGENT_PORT`): agent control-plane RPC (`guest/arcbox-agent/src/agent/linux/agent.rs`).
     - Port `2375` (`docker_api_vsock_port`): Docker API proxy (`guest/arcbox-agent/src/agent/linux/proxy.rs`).
     - Port `16443` (`kubernetes_api_vsock_port`): Kubernetes API proxy (`guest/arcbox-agent/src/agent/linux/proxy.rs`).
     - Port `2049`: NFSv4 host-mount relay (`guest/arcbox-agent/src/nfs.rs`).
     - SSH agent forwarding relay (`guest/arcbox-agent/src/ssh_auth.rs`).
     - Local CA leaf-signing channel (`guest/arcbox-agent/src/domains/certificates.rs`).
3. **Diagnostic RPCs are compile-time test-gated**:
   - `KillAgentRequest` and `MmapReadFileRequest` in `guest/arcbox-agent/src/rpc.rs` are decoded only under `#[cfg(test)]`; production builds reject them at decode time.
4. **Distro `machine_export` NFSv3 never listens on loopback**:
   - `guest/arcbox-agent/src/machine_export/server.rs` binds `<bridge_ip>:0` directly and installs top-of-`INPUT` `iptables` rules admitting only the host's bridge IPv4 peer(s) on `<bridge_if>` while dropping all other local or remote traffic to that port before serving requests. The export VFS also blocks symlink traversal into `/arcbox`.

## Consequences

- Containers, Kubernetes pods, and unprivileged guest users can no longer reach `arcbox-agent` RPCs, `dockerd`, the k3s API, the NFSv4 relay, SSH auth forwarding, or the CA signing channel over `AF_VSOCK` loopback.
- Every new vsock listener added to `arcbox-agent` must call `accept_host_only` instead of raw `VsockListener::accept()`, unless an explicit ADR documents a guest-accessible vsock service and its own authentication mechanism.
- Disabling `CONFIG_VSOCKETS_LOOPBACK` in `arcboxlabs/kernel` remains a defense-in-depth follow-up, but `accept_host_only` is the authoritative runtime invariant and must not be removed even after kernel loopback is disabled.

## Alternatives considered

- Adding `peer_cid` checks only inside individual RPC match arms: rejected as error-prone — new RPCs and raw stream proxies (2375, 16443, 2049, SSH auth, CA signing) bypass the RPC dispatcher and would remain exposed.
- Relying solely on a custom Docker seccomp profile blocking `AF_VSOCK`: rejected because it does not protect privileged containers, Kubernetes pods with custom seccomp profiles, or unprivileged users inside Distro VMs.
