# arcbox-docker

Docker REST API compatibility layer for ArcBox.

## Overview

This crate provides a Docker-compatible API server that allows existing Docker CLI tools to work with ArcBox seamlessly. It acts as a host-side compatibility and proxy layer: some endpoints are handled by ArcBox handlers while pass-through requests are forwarded to guest `dockerd`.

## Features

- **Container Operations**: create, start, stop, kill, rm, ps, inspect, logs, exec, attach, wait, pause, unpause, top, stats
- **Image Operations**: pull, push, list, remove, tag, prune
- **Volume Operations**: create, list, inspect, remove, prune
- **Network Operations**: list, inspect, create, remove (basic)
- **System Operations**: info, version, ping, events, df

When the guest reports read-only or unavailable persistent storage, ArcBox rejects known container, image, build, volume, and network mutations with a Docker JSON error and HTTP 503. Interactive attach requests, including WebSocket attach over GET, also count as mutations because stdin can trigger writes. Read requests, logs, inspection, stop, kill, and wait remain available. A missing observation from an older or disconnected guest does not invent a storage fault; Docker still reports operation errors. During an explicit storage recovery, ArcBox also rejects other mutating requests and prevents requests from starting the System VM. This protection remains after a failed operation or a check that leaves the System VM stopped. Use `abctl disk check` to stop the System VM, preserve its disks, and check them offline, or `abctl disk recover` to additionally restart and verify writes after the checks pass.

## Usage

The server listens on a private Unix socket (`0600` inside a `0700` runtime directory) that can be configured as a Docker context:

```bash
# Create and use ArcBox Docker context
docker context create arcbox --docker "host=unix://$HOME/.arcbox/run/docker.sock"
docker context use arcbox

# Now Docker CLI uses ArcBox
docker ps
docker run alpine echo hello
docker images
```

Buffered JSON handlers enforce request body byte limits, and `MountPolicy` (`src/host_path/guard.rs`) rejects container bind mounts and `local` bind volumes targeting guest `/arcbox`, host `<data_dir>` / `~/.arcbox`, `~/.config/arcbox` (`$XDG_CONFIG_HOME/arcbox`), or guest `/proc/<pid>/{root,cwd,fd,map_files}` and `/dev/fd` magic links.

Start, restart, stop, kill, remove, and rename resolve a canonical container ID before acquiring Runtime's per-container lock. ArcBox keeps that lock and an activity lease through the guest operation and host networking update. Names and short IDs use the same lock; the forwarded URI retains the original query.

Network connect and disconnect use the same lock and preserve all request fields except the canonicalized `Container` value. A forced disconnect can remove an orphan endpoint after its container disappears; that request preserves Docker's behavior and leaves host container ownership unchanged.

### Container trust for local HTTPS

On macOS, ArcBox adds its current public root CA after container creation and before a stopped container starts, caching the injected CA fingerprint across create and first start to skip redundant reconciliation. ArcBox delegates bundle updates to the guest agent's `InjectContainerCa` RPC (falling back to the Docker archive API when unavailable), preserving the image's original roots, file owner, permissions, and entrypoint. A later start replaces only the validated ArcBox section when the root certificate changes.

Disable injection for a container with:

```bash
docker run --label dev.arcbox.add-ca-certificates=false alpine
```

Supported bundle locations are `/etc/ssl/certs/ca-certificates.crt`, `/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem`, `/var/lib/ca-certificates/ca-bundle.pem`, `/etc/ca-certificates/extracted/tls-ca-bundle.pem`, and `/etc/ssl/cert.pem`. The bundle and its parent directories must not be symbolic links. Archive responses are limited to 4 MiB.

ArcBox skips read-only root filesystems, caller-mounted certificate paths, unresolved or symbolic mount paths, and containers that configure certificate environment variables. Injection does not update Java or Node built-in stores, hash-based certificate directories, running containers, guest-internal container creation, or image build stages. A restart refreshes the CA only when the container is already stopped; restarting a running container reports a skip and preserves Docker’s atomic restart operation. An image entrypoint or a package update can regenerate the system bundle after injection.

The creation response reports skipped injection in `Warnings`. Start and restart responses report skipped injection in the HTTP `Warning` header and daemon logs. Missing, expired, or stale public CA publication permits ordinary startup and does not inject an old root. Existing injected roots remain until a valid replacement is published and the container next starts. An archive read or write failure returns an explicit start error; creation preserves the new container ID and reports a warning so the caller can retry or remove the container.

## Architecture

```mermaid
flowchart LR
    cli[Docker CLI / API client]
    socket[ArcBox Docker Unix socket]
    version[Version prefix stripper<br/>/v1.xx removed for routing]
    trace[Trace middleware<br/>X-Trace-Id + tracing span]
    context[Request-context middleware<br/>resolve UtilityVmRole once]
    router[Axum router]
    handlers[ArcBox handlers<br/>only endpoints with host-side behavior]
    fallback[Smart fallback<br/>ordinary pass-through]
    proxy{Proxy protocol path}
    forward[forward.rs<br/>pooled HTTP/1.1]
    upload[upload.rs<br/>streamed uploads]
    upgrade[upgrade.rs<br/>HTTP upgrade tunnel]
    connector[connector.rs<br/>role → VM vsock]
    dockerd[guest dockerd]

    cli --> socket --> version --> trace --> context --> router
    router -->|create/start/stop/remove/build/exec-create| handlers
    router -->|all other Docker endpoints| fallback
    handlers --> proxy
    fallback --> proxy
    proxy -->|ordinary HTTP| forward
    proxy -->|build context / image load| upload
    proxy -->|attach / exec / BuildKit session| upgrade
    forward --> connector
    upload --> connector
    upgrade --> connector
    connector --> dockerd
```

The router strips Docker API version prefixes before route matching and stores
the original URI for proxy forwarding. A request-context middleware derives the
target utility VM role once from the URI and stores it in request extensions.
Requests then take one of three paths:

- **Local handlers** implement ArcBox-owned behavior such as host path
  normalization, workload role tracking, and lifecycle orchestration. The route
  table intentionally contains only these endpoints.
- **Ordinary pass-through** uses the Axum fallback for endpoints that do not
  need ArcBox-specific behavior, then relays non-upgrade HTTP/1.1 requests to
  guest `dockerd` through a pooled hyper client.
- **Special proxy forwarding** handles streaming uploads and HTTP upgrades with
  dedicated connection lifecycles instead of the ordinary pool.

Tracing spans are created at the request, routing, role-resolution, proxy, and
guest-connection boundaries. When `arcbox-daemon` runs with Sentry enabled, the
Sentry tracing layer receives these fields as context/breadcrumbs for Docker
proxy failures without logging request bodies or sensitive headers.

## Proxy Design

The proxy is split by protocol behavior rather than Docker endpoint category:

```mermaid
flowchart TB
    fallback[fallback.rs<br/>protocol classifier]
    direct[Explicit handlers<br/>host-side side effects]
    pooled[forward.rs<br/>GuestHttpClient]
    session[session.rs<br/>hyper-util pool]
    upload[upload.rs<br/>bounded body pump]
    upgrade[upgrade.rs<br/>raw upgrade handshake]
    headers[headers.rs<br/>end-to-end header filtering]
    uri[uri.rs<br/>guest path/query]
    connector[connector.rs<br/>VsockConnector]

    fallback -->|non-upgrade HTTP| pooled
    direct -->|ordinary proxied subcalls| pooled
    fallback -->|large upload| upload
    fallback -->|Connection: Upgrade| upgrade
    pooled --> session
    pooled -. normalizes .-> uri
    upload -. filters .-> headers
    upload -. normalizes .-> uri
    upgrade -. raw HTTP head .-> uri
    session --> connector
    upload --> connector
    upgrade --> connector
```

| Module | Responsibility |
| --- | --- |
| `connector.rs` | Production vsock connection establishment via `arcbox-core` runtime |
| `forward.rs` | Ordinary HTTP/1.1 request/response forwarding |
| `upload.rs` | Large streamed upload requests, including build contexts and image loads |
| `upgrade.rs` | HTTP upgrade tunnels for attach, exec, and BuildKit-style streams |
| `fallback.rs` | Catch-all forwarding for routes not explicitly handled by Axum |
| `headers.rs` | End-to-end header filtering and forwarding rules |
| `session.rs` | Guest HTTP client/session setup and pooled client adapter |
| `uri.rs` | Guest path/query normalization |

### Ordinary HTTP forwarding

Ordinary non-upgrade requests use `GuestHttpClient`, which wraps
`hyper-util::client::legacy::Client` with HTTP/1.1 connection pooling:

- up to 8 idle guest connections per internal authority;
- 30 second idle timeout;
- response bodies stream back to the Docker CLI without full buffering;
- hyper-util returns a connection to the pool only after the response body is
  fully consumed, and discards it if the body is dropped early or errors.

The pool key is the request URI authority, so ArcBox uses internal authorities
to separate utility VM roles:

```mermaid
flowchart LR
    native[http://native.arcbox.internal/...] --> nativeRole[UtilityVmRole::Native]
    rosetta[http://rosetta.arcbox.internal/...] --> rosettaRole[UtilityVmRole::Rosetta]
    nativeRole --> nativePool[Native idle connection pool]
    rosettaRole --> rosettaPool[Rosetta idle connection pool]
```

The internal authority is only for hyper-util pooling and role selection. The
guest request still carries `Host: localhost` and is sent over the selected
vsock connection.

### Upload and upgrade paths

Streaming uploads and HTTP upgrades intentionally do not use the ordinary
pooled client:

- upload forwarding can return the guest response while the client request body
  is still draining in the background;
- upgrade forwarding takes ownership of the raw HTTP/1.1 connection and then
  tunnels bytes after the `101 Switching Protocols` response.

Keeping these paths on dedicated connections avoids corrupting pooled HTTP/1.1
state with partially-drained request bodies or upgraded protocols.

### Guest transport

Production proxy connections are opened through `VsockConnector`, which asks
`arcbox-core` for the selected utility VM's dockerd vsock port. The underlying
file descriptor is wrapped by `arcbox_transport::vsock::VsockStream`, giving
the proxy one async stream abstraction for both production vsock and Unix-socket
integration tests.

### Guest Docker readiness

`arcbox-core` owns the slow readiness path: starting the utility VM, asking the
guest agent to ensure the container runtime, and validating the reported vsock
endpoint. `arcbox-docker` owns Docker HTTP readiness because only the proxy can
prove that guest `dockerd` accepted and answered a real Docker request.

Before a request is forwarded, `ProxyState` asks `GuestDockerReadiness` to
verify the selected `UtilityVmRole`. Readiness is tracked per role with an
explicit state machine:

```mermaid
stateDiagram-v2
    [*] --> Unverified
    Unverified --> Verifying: prepare runtime + GET /_ping
    Verifying --> Verified: success
    Verifying --> Unverified: prepare or _ping failed
    Verified --> Unverified: transport/proxy failure
```

Only one caller performs the runtime preparation and `_ping` while a role is in
`Verifying`; concurrent callers wait for the state change and then reuse the
result. Any forwarding, upload, or upgrade transport error invalidates that
role's readiness so the next request re-runs the slow readiness path and then
verifies guest `dockerd` with another `_ping`.

This keeps the ownership boundary clear:

- `arcbox-core`: VM lifecycle, guest agent runtime readiness, endpoint shape.
- `arcbox-docker`: HTTP verification, readiness caching, transport-failure
  invalidation.

## API Version

- **Host route compatibility:** any `/v{major}.{minor}` prefix, plus unversioned
  routes. `strip_api_version_prefix` removes the prefix before route matching
  and forwards the original URI, so there is no supported range to maintain
  here — guest `dockerd` does the negotiating. The bundled CLI sends `v1.52`.
- **Version payload source:** `/version` and related system metadata are reported by guest `dockerd`

## Testing

Focused proxy checks:

```bash
cargo test -p arcbox-docker proxy::
cargo test -p arcbox-docker --test proxy_integration
cargo test -p arcbox-docker api::tests::readiness
```

The integration tests run against a mock guest `dockerd` over a Unix socket, so
they do not require a VM. They cover ordinary forwarding, pooled session reuse,
early body-drop discard behavior, streaming forwarding, and HTTP upgrade
handling. The readiness unit tests cover the explicit state transitions,
per-role isolation, invalidation, and concurrent verification serialization.

## License

MIT OR Apache-2.0
