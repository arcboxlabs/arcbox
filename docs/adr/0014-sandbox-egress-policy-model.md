# ADR 0014: Sandbox outbound traffic defaults to `EgressPolicy::SandboxRestricted` with explicit opt-in switches across VZ, HV, and nested Firecracker

- Status: accepted (2027-01-01)
- Deciders: ArcBox maintainers
- Commits / PRs: `811a9e89`, `a8550dbf`, `279af852`, `0dc533af`, `e9942190`, `a8521355`, `4fd95648`, `c4de2f31`, `67f7320e`, `453d15dc..aad88f81`, `7d1e59cc`, `8eb158e3..f719e454`, `2e6aeec7`, `1146d0c2..d7f7d569`, `af5b8184`, `f9ccb88d`, `074a1647..c83c69fe`, `a88dc3b0`
- Evidence: [2027-01-01 P0 security hardening and P-01..P-07 log](../logs/2027-01-01-p0-hardening-and-p01-p07.md) (item `V-05`)

## Context

Host sandboxes (VZ and HV) previously reused `DefaultEgress` without an isolation policy, automatically rewriting traffic addressed to the virtual gateway `10.0.2.1` to macOS host loopback `127.0.0.1` and permitting unrestricted access to `::1`, cloud/link-local addresses (`169.254.0.0/16`), RFC 1918 LAN services, and host system-proxy SSRF targets. Nested Firecracker sandboxes inside the System VM similarly forwarded across `FORWARD` rules that could reach the System VM, sibling sandboxes, Docker/k3s networks, and internal `*.arcbox.local` DNS names.

Because AI coding agents and untrusted workloads run inside sandboxes with autonomous permissions, leaving host loopback and the local network reachable by default broke the VM isolation boundary.

## Decision

1. **Three-mode `EgressPolicy` governs every datapath** (`common/arcbox-proxy/src/egress/policy.rs`):
   - `EgressPolicy::Permissive`: default for the System VM (Docker) and Distro machines. Rewrites direct IPv4 `gateway_ip` (`10.0.2.1`) to host `127.0.0.1` (preserving `host.docker.internal` / `:host-gateway`) and permits LAN access, while blocking forged direct destinations to `0.0.0.0/8`, `127.0.0.0/8`, `::/128`, `::1/128`, and IPv6-embedded forms of those ranges or the gateway.
   - `EgressPolicy::SandboxRestricted { allow_host, allow_host_ports, allow_local_network }`: default for all sandboxes (VZ, HV, and nested Firecracker). Permits global unicast Internet traffic plus virtual gateway DHCP (`UDP *:67`) and DNS (`UDP <gateway>:53`). Denies the virtual gateway (`10.0.2.1` on host datapaths, `169.254.100.1` / pool gateway on nested TAPs) unless `allow_host` is true or the destination port is listed in `allow_host_ports`. Denied TCP flows receive `RST`; denied UDP and ICMP frames are dropped.
   - `EgressPolicy::Disabled`: complete outbound isolation (`--network none`), admitting only DHCP (`UDP *:67`) where an interface exists and denying all routed egress and DNS.
2. **Blocked address ranges and SSRF guards are uniform and unwrap embedded IPv4**:
   - Before classification, IPv4-mapped (`::ffff:0:0/96`) and NAT64 (`64:ff9b::/96`) addresses are unwrapped to IPv4; IPv6-embedded forms of `gateway_ip` are unconditionally denied even when `allow_host` or `allow_local_network` is set.
   - Always-blocked under `SandboxRestricted` (cannot be opened by `allow_local_network`): IPv4 `0.0.0.0/8`, `127.0.0.0/8`, `169.254.0.0/16`, `224.0.0.0/4`, `240.0.0.0/4`, and IPv6 `::/128`, `::1/128`, IPv4-compatible `::/96`, `fe80::/10`, `ff00::/8`, `2001:db8::/32`, and `64:ff9b::/96`.
   - Local-network ranges blocked by default and opened only by `allow_local_network`: IPv4 `10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, `100.64.0.0/10`, and IPv6 ULA `fc00::/7`.
   - Host system-proxy and DNS connectors reject local/private suffixes (`localhost`, `*.local`, `*.internal`), non-canonical `inet_aton` numeric/hex IPv4 forms (`127.1`, `0177.0.0.1`, `0x7f000001`), and any hostname whose DNS resolution yields a blocked address.
3. **Opt-in exceptions use additive `NetworkSpec` fields across Proto, CLI, and SDKs**:
   - `rpc/arcbox-protocol/proto/arcbox/sandbox/v1/sandbox.proto` adds `repeated uint32 allow_host_ports = 2`, `bool allow_host = 3`, and `bool allow_local_network = 4` to `NetworkSpec`, with matching fields in `TemplateDefaults`.
   - `abctl sandbox create`, `abctl sandbox template build`, and `abctl claude` expose `--network <enabled|none>`, `--allow-host-port <PORT>` (repeatable), `--allow-host`, and `--allow-local-network`; Rust, Python, and TypeScript SDKs propagate the same fields.
   - Combining `NETWORK_MODE_NONE` with any `allow_*` flag is rejected as `INVALID_ARGUMENT` at both CLI and service layers. Passing egress flags to sandbox restore or a reused `abctl claude` sandbox is rejected so callers cannot assume policy mutated on an existing VM.
4. **Enforcement spans all three sandbox backends through `SandboxNetworkPolicyHook`**:
   - **Host VZ**: `HostSandboxEgressHook` pushes per-VM `EgressPolicy` into `HostNetwork` (`virt/arcbox-host-net`) before activation; default is `SandboxRestricted`.
   - **Host HV**: `HostSandboxEgressHook` pushes per-VM `EgressPolicy` into `HvDriver` (`virt/arcbox-hv-driver`), which passes `--egress-policy` (defaulting to `sandbox_restricted`) to each `arcbox-hv-vmm` process and its `GuestNatOptions`.
   - **Nested Firecracker**: System VM `init` installs `ARCBOX-SANDBOX-INPUT`, `ARCBOX-SANDBOX-EGRESS` (blocking sibling `vmtap+`, `docker+`, `br-+`, `cni+`, loopback, link-local, `172.20.0.0/16`, `172.17.0.0/16`, `10.42.0.0/16`, `10.43.0.0/16`, multicast/reserved before `ARCBOX-SANDBOX-ALLOW`, and RFC 1918 / RFC 6598 after it), disables IPv6 on sandbox TAPs, and applies/sweeps tagged `arcbox-egress:<tap>` per-TAP rules via `arcbox-tap-net` (including `10.0.2.0/24` protection on `allow_local_network`). `GuestDnsServer` refuses internal `*.arcbox.local` discovery from nested sandbox peers.

## Consequences

- Sandboxes can reach public Internet APIs out of the box, while host loopback services, cloud metadata IPs, LAN hosts, and sibling sandboxes/containers are unreachable unless explicitly granted.
- Workloads that need a local host service (for example, an Ollama or proxy port on the Mac) must pass `--allow-host-port <PORT>` (or `--allow-host`), and workloads that need corporate RFC 1918 endpoints must pass `--allow-local-network`.
- Any future network backend or proxy connector added for sandboxes must accept `EgressPolicy` and default to `EgressPolicy::sandbox_restricted()`, never `EgressPolicy::Permissive`.

## Alternatives considered

- Defaulting sandboxes to `--network none`: rejected because AI coding agents (`abctl claude`) and package installs require public Internet access by default; explicit `--network none` remains available for fully offline execution.
- Enforcing egress filtering only inside the guest kernel: rejected because a sandbox guest runs arbitrary root code and controls its own network stack; enforcement must live outside the sandbox (host datapath on VZ/HV, System VM netfilter on nested Firecracker).
