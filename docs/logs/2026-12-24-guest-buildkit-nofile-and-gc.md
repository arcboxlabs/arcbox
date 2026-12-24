# 2026-12-24 — System VM `serve` raises `RLIMIT_NOFILE` for BuildKit `RUN` steps, and `daemon.json` seeds a 20 GB BuildKit GC cache budget

- Type: change
- Area: `arcbox-agent` (`init`, `main`, `agent/linux/runtime`, `docker_config`)
- Commits / PRs: this change
- Related: [2026-11-02 daemon open-file limit log](2026-11-02-daemon-nofile-limit.md), [Boot assets](../boot-assets.md), [Disk reclaim](../disk-reclaim.md)

## Problem or trigger

Two BuildKit defaults failed during sequential production image builds on an
HV System VM (`dockerd 29.9.2`, `containerd 2.4.2`, `BuildKit v0.34.0`, boot
assets `0.8.12`):

1. **`EMFILE` in `docker build` `RUN` steps without `--ulimit`**:
   Building a large SvelteKit / Vite frontend image (`cypresso-ui`, 6 GiB V8
   heap bundle) with plain `docker build .` failed at `187.03 s` inside
   `@sveltejs/adapter-node` with `EMFILE: too many open files` unless
   `--ulimit nofile=65536:65536` was passed explicitly. Even though
   `/etc/docker/daemon.json` sets `"default-ulimits"` to `1048576:1048576`
   (which `docker run` containers receive), every `docker build` `RUN` step
   ran with `soft=1024, hard=4096`:
   - Under BusyBox `init` (`/sbin/init` as PID 1, `soft=1024, hard=4096`),
     `/etc/init.d/rcS` invokes `arcbox-agent init` (`Mode::Init`) as a
     short-lived child process that raised `RLIMIT_NOFILE` on itself and
     exited.
   - The long-running `arcbox-agent` (`Mode::Serve`, respawned by PID 1 from
     `/etc/inittab`) only ran `init_system()` when `std::process::id() == 1`,
     so it inherited `soft=1024, hard=4096` from PID 1.
   - `containerd` and `dockerd` inherited that `4096` hard ceiling. Go's
     `os.init` saves the startup `{1024, 4096}` limit, raises its own soft
     limit to `Max` (`4095:4096` in `/proc/<pid>/limits`), and restores the
     saved `1024:4096` across child `fork`/`exec` (`containerd` →
     `containerd-shim-runc-v2` → `runc`). Because `dockerd`'s embedded
     BuildKit OCI worker does not apply `daemon.json`'s `default-ulimits` to
     `RUN` containers, BuildKit steps inherited `1024:4096`.

2. **Immediate BuildKit GC eviction of multi-gigabyte layer caches**:
   During an 8-image build pass starting from `0 B` cache, a `1.93 GB` Python
   / LibreOffice worker image (`doc-worker`) had its regular BuildKit layer
   snapshots evicted by background GC immediately upon build completion,
   forcing a `99.77 s` warm rebuild instead of `<1 s`:
   - `metadata_volume.rs` bind-mounts `/var/lib/docker/buildkit` onto
     `/run/arcbox/metadata/docker-buildkit` on the ~2.04 GB (`1.90 GiB`,
     `/dev/vdc`) ext4 metadata disk, while actual containerd and BuildKit
     layer snapshots live on the 8.0 TiB sparse Btrfs data volume
     (`/run/arcbox/data`).
   - With `builder.gc` unset in `/etc/docker/daemon.json`, BuildKit derived
     its automatic disk-percentage GC thresholds from
     `statfs("/var/lib/docker/buildkit")`, capping general build cache rules
     (`rule#1`–`rule#3`) at `Max Used Space: 1.863GiB` (`Reserved Space:
     953.7MiB`) and cache mounts / local sources (`rule#0`) at
     `Max Used Space: 488.3MiB`.

## What was done

- **System VM `serve` `RLIMIT_NOFILE` elevation (`init.rs`, `main.rs`, `agent/linux/runtime.rs`)**:
  - Exposed best-effort `init::raise_fd_limits()` and wired it into both the
    `Guest::SystemVm` `Mode::Serve` startup path and
    `ensure_runtime_prerequisites()` before spawning `containerd` and
    `dockerd`.
  - `raise_fd_limits()` ensures `/proc/sys/fs/nr_open` is at least
    `NOFILE_LIMIT` (`1_048_576`), clamps the target to `nr_open`, never lowers
    an already higher inherited soft or hard limit, falls back to lifting the
    soft limit up to the inherited hard limit when `CAP_SYS_RESOURCE` is
    absent, logs warnings rather than panicking or aborting, and leaves
    `Guest::DistroMachine` and `Guest::StorageRecovery` untouched.
- **Overridable 20 GB BuildKit GC default (`docker_config.rs`)**:
  - Separated `overridable_defaults()` from `owned_keys()` in
    `docker_config.rs` and seeded
    `"builder": { "gc": { "enabled": true, "defaultKeepStorage": "20GB" } }`
    in `/etc/docker/daemon.json`, keeping `"builder"` outside `OWNED_KEYS`.
  - Added recursive object merging for overridable defaults so operator
    `[docker.engine]` settings in `config.toml` (`/arcbox/config/docker-engine.json`)
    can override `builder.gc.defaultKeepStorage`, disable GC
    (`"enabled": false`), add sibling keys such as `builder.entitlements`
    without losing the GC defaults, or switch retention strategies
    (`defaultReservedSpace` or custom `policy`, automatically clearing the
    seeded `defaultKeepStorage` key so `dockerd` sees a single retention
    directive).

## Evidence

Host: Apple M5, 32 GB RAM, macOS 27.2.1 (`Darwin 27.2.0` arm64). Isolated HV
System VM (`ARCBOX_VM_BACKEND=hv`, boot assets `0.8.12`, Linux
`6.18.38-arcbox`, `dockerd 29.9.2`, `containerd 2.4.2`, `BuildKit v0.34.0`),
comparing the pre-fix guest agent (`1510fb42`) against the post-fix static
`aarch64-unknown-linux-musl` guest agent (`4dfc21ce`) in fresh isolated
`--data-dir` instances:

| Check | Before (`1510fb42`) | After (`4dfc21ce`) |
|---|---|---|
| `/proc/1/limits` (`/sbin/init` `Max open files` soft : hard) | `1024 : 4096` | `1024 : 4096` |
| `arcbox-agent` (`serve`) `Max open files` soft : hard | `1024 : 4096` | `1048576 : 1048576` |
| `containerd` `Max open files` soft : hard | `4095 : 4096` | `1048576 : 1048576` |
| `dockerd` `Max open files` soft : hard | `4095 : 4096` | `1048576 : 1048576` |
| `docker build --no-cache` `RUN ulimit -Sn : -Hn` (no `--ulimit`) | `1024 : 4096` | `1048576 : 1048576` |
| `buildx inspect` `rule#0` (`exec.cachemount` / `source.local`) | `Max Used Space: 488.3MiB` | `Max Used Space: 2.764GiB` |
| `buildx inspect` `rule#1`–`rule#3` (`All: true`) | `Reserved Space: 953.7MiB`, `Max Used Space: 1.863GiB` | `Reserved Space: 20GiB` (`1.863GiB` `Max Used Space` cap removed) |

Validation gates and E2E coverage:

- Unit and integration tests on `aarch64-unknown-linux-musl`:
  `cargo clippy -p arcbox-agent --target aarch64-unknown-linux-musl --all-targets`
  (zero warnings in touched files),
  `cargo test -p arcbox-agent --target aarch64-unknown-linux-musl --lib --bins`
  (128 lib + 423 bin passed), and
  `cargo test -p arcbox-agent --target aarch64-unknown-linux-musl --test dns_aliases`
  (7 passed), covering `plan_nofile_limit` / `plan_unprivileged_soft_limit`
  clamping and non-lowering invariants as well as `daemon.json` `"builder"`
  deep-merge, retention-strategy replacement, and `OWNED_KEYS` protection.
- Isolated HV E2E: `ARCBOX_VM_BACKEND=hv cargo test -p arcbox-e2e --test boot_assets -- --ignored`
  with the new `arcbox-agent` staged (`daemon is ready elapsed_seconds=3`,
  full container lifecycle and NFS export read-through passed, clean daemon
  exit 0).

## Follow-ups

- BuildKit's `rule#0` (`exec.cachemount` / `source.local`) `Max Used Space`
  still scales dynamically from `defaultKeepStorage` (`2.764 GiB` at a `20 GB`
  keep-storage budget); operators building workloads with larger persistent
  cache mounts can raise `builder.gc.defaultKeepStorage` or define an explicit
  `builder.gc.policy` under `[docker.engine]` in `config.toml`.
