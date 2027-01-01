//! macOS VM-based execution of darwin runner jobs.
//!
//! Each accepted darwin job boots a disposable macOS guest through the local
//! `arcbox-daemon` (its `MacosService` gRPC on the daemon socket), then runs
//! the Actions runner **baked into the base image** over SSH:
//!
//! 1. copy-on-write clone + boot (`Create`/`Start` — the daemon enforces the
//!    two-guests-per-host Apple license cap, so a `Start` failure is an
//!    admission signal, not a fault),
//! 2. resolve the guest address (`Inspect` reports its DHCP lease),
//! 3. `ssh admin@guest run.sh --jitconfig …` — the session's exit is the
//!    job's completion,
//! 4. `Remove(force)` — destroying the guest is teardown *and* cancellation;
//!    there is no in-guest process management.
//!
//! The guest contract for the built-in ArcBox macOS runner image
//! (`macos-runner-image-builder`) installs the runner at [`GUEST_RUNNER_SCRIPT`].
//! Guest SSH authentication prefers explicit credentials from the environment
//! (`ARCBOX_RUNNER_MACOS_SSH_KEY_FILE`, `ARCBOX_RUNNER_MACOS_SSH_PASSWORD_FILE`,
//! or `ARCBOX_RUNNER_MACOS_SSH_PASSWORD`, with optional
//! `ARCBOX_RUNNER_MACOS_SSH_USER`). The legacy `admin`/`admin` image-contract
//! fallback is restricted strictly to private local RFC1918 vmnet guest
//! addresses and only permitted for the built-in `tahoe-base` stream (or when
//! explicitly opted into via `ARCBOX_RUNNER_MACOS_ALLOW_DEFAULT_SSH=true`).

use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use arcbox_connect::v1::{
    CreateMacosMachineRequest, Empty, InspectMacosMachineRequest, MacosImagePullEvent,
    MacosImagePullRequest, MacosImageSummary, MacosServiceClient, RemoveMacosMachineRequest,
    StartMacosMachineRequest,
};
use connectrpc::Protocol;
use connectrpc::client::{ClientConfig, Http2Connection, SharedHttp2Connection};
use russh::client::{Config as SshConfig, Handle as SshHandle};
use russh::keys::{HashAlg, PrivateKeyWithHashAlg};
use russh::{ChannelMsg, Disconnect};
use tracing::{debug, info, warn};

use crate::config::DEFAULT_MACOS_RUNNER_IMAGE;
use crate::host;
use crate::joblog::{JobLog, validate_job_id};

const DEFAULT_GUEST_SSH_USER: &str = "admin";
const LEGACY_IMAGE_SSH_PASSWORD: &str = "admin";
const GUEST_RUNNER_SCRIPT: &str = "/Users/admin/actions-runner/run.sh";
const SSH_PORT: u16 = 22;

const ENV_MACOS_SSH_USER: &str = "ARCBOX_RUNNER_MACOS_SSH_USER";
const ENV_MACOS_SSH_KEY_FILE: &str = "ARCBOX_RUNNER_MACOS_SSH_KEY_FILE";
const ENV_MACOS_SSH_PASSWORD_FILE: &str = "ARCBOX_RUNNER_MACOS_SSH_PASSWORD_FILE";
const ENV_MACOS_SSH_PASSWORD: &str = "ARCBOX_RUNNER_MACOS_SSH_PASSWORD";
const ENV_MACOS_ALLOW_DEFAULT_SSH: &str = "ARCBOX_RUNNER_MACOS_ALLOW_DEFAULT_SSH";

/// Concurrent in-flight requests the daemon transport will buffer — a
/// couple of unary calls plus one progress stream never queue.
const TRANSPORT_BUFFER: usize = 32;

/// Progress stream from `MacosService.ImagePull`, concretized for the
/// daemon transport below via the public associated types.
pub type PullStream = connectrpc::client::ServerStream<
    <SharedHttp2Connection as connectrpc::client::ClientTransport>::ResponseBody,
    <MacosImagePullEvent as connectrpc::HasMessageView>::View<'static>,
>;

/// Budget for a freshly started guest to acquire its DHCP lease and answer
/// SSH. First boots take minutes; the DHCP lease appears well before
/// login-dependent services, so one budget spans both waits.
const GUEST_READY_BUDGET: Duration = Duration::from_secs(300);
const READY_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// Deterministic per-job guest name, so redeliveries and interrupted
/// startups can always find (and remove) whatever an earlier attempt
/// created — and a crashed agent's leftovers are recognizable at startup.
fn machine_name(job_id: &str) -> String {
    format!("runner-{job_id}")
}

/// Everything the VM runner needs to execute one job.
pub struct RunSpec<'a> {
    /// Job identifier, used as the guest name suffix.
    pub job_id: &'a str,
    /// Base64-encoded JIT runner config, passed through to `run.sh`.
    pub encoded_jit_config: &'a str,
    /// Base image the guest boots from — the live-settable
    /// `macos_runner_image`, read fresh by the caller for each job.
    pub runner_image: &'a str,
    /// Where the guest session's combined output is captured. `None` runs
    /// the job without a log rather than failing it.
    pub log: Option<JobLog>,
}

/// The stream part of an image reference: `"tahoe-base@2026.07.03"` →
/// `"tahoe-base"`. Installed images are registered under their stream name.
fn stream_name(reference: &str) -> &str {
    reference.split_once('@').map_or(reference, |(s, _)| s)
}

/// Runs darwin jobs in disposable macOS guests via the local arcbox-daemon.
#[derive(Clone)]
pub struct VmRunner {
    client: MacosServiceClient<SharedHttp2Connection>,
}

impl VmRunner {
    /// Connect to the daemon socket and prove it can serve VM jobs: its
    /// `MacosService` must answer, and `default_image` must be installed.
    /// Also sweeps `runner-*` guests left behind by a crashed agent.
    ///
    /// `default_image` is a readiness parameter, not stored: live jobs use
    /// whatever `macos_runner_image` is current at dispatch time
    /// ([`RunSpec::runner_image`]).
    pub async fn new(daemon_socket: &Path, default_image: &str) -> Result<Self> {
        let runner = Self::connect(daemon_socket).await?;
        runner
            .installed_image(default_image)
            .await
            .with_context(|| {
                format!(
                    "macOS runner image '{default_image}' is not available — run \
                     `arcbox-runner-agent prepare macos-runner-image` (or `abctl macos \
                     image pull {default_image}`) first"
                )
            })?;
        runner.sweep_leftovers().await;
        info!(image = default_image, "macOS VM backend available");
        Ok(runner)
    }

    /// Connect to the daemon socket and prove it speaks `MacosService` (an
    /// older daemon without it answers Unimplemented) — the first half of
    /// [`Self::new`], with no installed-image requirement.
    /// `RunnerImageService.Prepare` uses this to pull an image through a
    /// daemon whose backend is not yet active: the missing image is exactly
    /// what that pull is about to fix, so demanding the full readiness
    /// probe first would be circular.
    pub async fn connect(daemon_socket: &Path) -> Result<Self> {
        // Speak the gRPC protocol: the daemon's Connect router answers it,
        // and so does the tonic mock daemon in tests — which thereby stays
        // an independent-implementation interop check.
        let authority = "http://localhost".parse().expect("static authority parses");
        let transport =
            Http2Connection::lazy_unix(daemon_socket, authority).shared(TRANSPORT_BUFFER);
        let config = ClientConfig::new("http://localhost".parse().expect("static base URI parses"))
            .with_protocol(Protocol::Grpc);
        let client = MacosServiceClient::new(transport, config);
        client
            .image_list(Empty::default())
            .await
            .context("daemon does not serve macOS guests (MacosService.ImageList failed)")?;
        Ok(Self { client })
    }

    /// Force-remove every `runner-*` guest. Only this agent creates such
    /// names (the control socket is a per-host singleton), so anything
    /// matching is an orphan from a previous process.
    async fn sweep_leftovers(&self) {
        let client = self.client.clone();
        let machines = match client.list(Empty::default()).await {
            Ok(response) => response.into_owned().machines,
            Err(e) => {
                warn!(error = %e, "listing leftover runner guests failed");
                return;
            }
        };
        for machine in machines {
            if machine.name.starts_with("runner-") {
                warn!(name = %machine.name, "removing leftover runner guest");
                remove_vm(&client, &machine.name).await;
            }
        }
    }

    /// Force-remove the guest named for `job_id`, if any — awaited and
    /// idempotent. Remove-before-bind ahead of a create, and the cleanup
    /// when cancellation interrupts [`start`](Self::start) mid-flight.
    pub async fn remove_job_vm(&self, job_id: &str) {
        let client = self.client.clone();
        remove_vm(&client, &machine_name(job_id)).await;
    }

    /// Pull `reference` through the daemon, returning its progress stream
    /// (terminal event: stage `"done"`). `RunnerImageService.Prepare` drives
    /// this to converge `macos_runner_image` onto its target; a pull the
    /// daemon already has registered completes immediately, so
    /// re-preparation is cheap when nothing changed.
    pub async fn pull(&self, reference: &str) -> Result<PullStream> {
        let stream = self
            .client
            .image_pull(MacosImagePullRequest {
                reference: reference.to_owned(),
                manifest_url: String::new(),
                ..Default::default()
            })
            .await
            .with_context(|| format!("pulling macOS image '{reference}' through the daemon"))?;
        Ok(stream)
    }

    /// Provision a guest for `spec` and start the runner in it, returning a
    /// handle to await. Returning `Ok` means the runner command has been
    /// issued over SSH — the caller can then accept the offer. Any failure
    /// up to there is an error so the caller rejects and the platform
    /// re-offers (a `Start` refused by the daemon's two-guest cap lands
    /// here too). On error nothing is left behind; on a dropped future the
    /// caller owns cleanup via [`Self::remove_job_vm`] (the returned
    /// handle's guard covers only post-return panics).
    pub async fn start(&self, spec: RunSpec<'_>) -> Result<RunningVm> {
        validate_job_id(spec.job_id)?;
        validate_jit_config(spec.encoded_jit_config)?;
        let command = format!(
            "{GUEST_RUNNER_SCRIPT} --jitconfig '{}'",
            spec.encoded_jit_config
        );
        self.start_with_command(&spec, &command).await
    }

    /// [`start`](Self::start) with the guest command explicit, so the
    /// daemon-backed integration test below can exercise the full
    /// provision→ssh→exec→destroy cycle without a real runner invocation.
    async fn start_with_command(&self, spec: &RunSpec<'_>, command: &str) -> Result<RunningVm> {
        validate_job_id(spec.job_id)?;
        let ssh_auth = GuestSshAuth::resolve_from_env(spec.runner_image)?;
        let name = machine_name(spec.job_id);
        let client = self.client.clone();

        // The name is deterministic per job, so a redelivery after a crash
        // that left an orphan would otherwise collide on create.
        remove_vm(&client, &name).await;

        let image = self.installed_image(spec.runner_image).await?;
        let (cpus, memory_mib) = guest_size(&image, host::cpu_cores(), host::mem_mib());
        client
            .create(CreateMacosMachineRequest {
                name: name.clone(),
                image: image.name.clone(),
                cpus,
                memory_mib,
                ..Default::default()
            })
            .await
            .context("creating macOS guest")?;

        // Everything from here on owns a guest; tear it down on any error.
        let provisioned = async {
            client
                .start(StartMacosMachineRequest {
                    name: name.clone(),
                    ..Default::default()
                })
                .await
                .context("starting macOS guest (a two-guest license-cap refusal lands here)")?;

            let deadline = tokio::time::Instant::now() + GUEST_READY_BUDGET;
            let ip = self.await_ip(&name, deadline).await?;
            let guest_ip = validate_guest_ip(&ip)?;
            let ssh = connect_ssh(guest_ip, &ssh_auth, deadline).await?;

            let channel = ssh
                .channel_open_session()
                .await
                .context("opening SSH session channel")?;
            channel
                .exec(true, command)
                .await
                .context("starting the runner over SSH")?;
            info!(job_id = spec.job_id, guest = %name, ip, "runner started (vm)");
            Ok(RunningVm {
                client: client.clone(),
                guard: VmGuard::new(client.clone(), name.clone()),
                name: name.clone(),
                ssh,
                channel,
                log: spec.log.clone(),
            })
        }
        .await;

        if provisioned.is_err() {
            remove_vm(&client, &name).await;
        }
        provisioned
    }

    /// The installed image `reference` resolves to, with its manifest
    /// minimums. Not being installed is a per-job failure (reject), not a
    /// backend fault: the image may have been removed since the probe.
    async fn installed_image(&self, reference: &str) -> Result<MacosImageSummary> {
        let client = self.client.clone();
        let images = client
            .image_list(Empty::default())
            .await
            .context("listing daemon macOS images")?
            .into_owned()
            .images;
        images
            .into_iter()
            .find(|i| i.name == stream_name(reference))
            .with_context(|| format!("macOS runner image '{reference}' is not installed"))
    }

    /// Poll `Inspect` until the guest reports its DHCP-lease address.
    async fn await_ip(&self, name: &str, deadline: tokio::time::Instant) -> Result<String> {
        let client = self.client.clone();
        loop {
            let info = client
                .inspect(InspectMacosMachineRequest {
                    name: name.to_owned(),
                    ..Default::default()
                })
                .await
                .context("inspecting macOS guest")?
                .into_owned();
            if !info.ip_address.is_empty() {
                return Ok(info.ip_address);
            }
            if info.state == "stopped" {
                bail!("macOS guest stopped before acquiring an address");
            }
            if tokio::time::Instant::now() >= deadline {
                bail!(
                    "macOS guest did not acquire an address within {}s",
                    GUEST_READY_BUDGET.as_secs()
                );
            }
            tokio::time::sleep(READY_POLL_INTERVAL).await;
        }
    }
}

/// Guest sizing: all host cores (VZ time-shares them), half the host's
/// memory (at most two guests run concurrently), floored to the image
/// manifest's minimums.
fn guest_size(image: &MacosImageSummary, host_cores: u32, host_mem_mib: u64) -> (u32, u64) {
    let cpus = host_cores.max(u32::try_from(image.minimum_cpu_count).unwrap_or(u32::MAX));
    let memory_mib = (host_mem_mib / 2).max(image.minimum_memory_mib);
    (cpus, memory_mib)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum GuestSshMethod {
    KeyFile(PathBuf),
    Password(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GuestSshAuth {
    user: String,
    method: GuestSshMethod,
}

#[derive(Default)]
struct SshEnvOverrides {
    user: Option<String>,
    key_file: Option<PathBuf>,
    password_file: Option<PathBuf>,
    password: Option<String>,
    allow_default_ssh: Option<String>,
}

impl GuestSshAuth {
    fn resolve_from_env(runner_image: &str) -> Result<Self> {
        Self::resolve(
            runner_image,
            SshEnvOverrides {
                user: std::env::var(ENV_MACOS_SSH_USER).ok(),
                key_file: std::env::var_os(ENV_MACOS_SSH_KEY_FILE).map(PathBuf::from),
                password_file: std::env::var_os(ENV_MACOS_SSH_PASSWORD_FILE).map(PathBuf::from),
                password: std::env::var(ENV_MACOS_SSH_PASSWORD).ok(),
                allow_default_ssh: std::env::var(ENV_MACOS_ALLOW_DEFAULT_SSH).ok(),
            },
        )
    }

    fn resolve(runner_image: &str, env: SshEnvOverrides) -> Result<Self> {
        let user = match env.user {
            Some(u) if !u.trim().is_empty() => u.trim().to_owned(),
            _ => DEFAULT_GUEST_SSH_USER.to_owned(),
        };

        if let Some(key_path) = env.key_file.filter(|p| !p.as_os_str().is_empty()) {
            return Ok(Self {
                user,
                method: GuestSshMethod::KeyFile(key_path),
            });
        }

        if let Some(pw_file) = env.password_file.filter(|p| !p.as_os_str().is_empty()) {
            let raw = std::fs::read_to_string(&pw_file).with_context(|| {
                format!(
                    "reading macOS guest SSH password from {}",
                    pw_file.display()
                )
            })?;
            let pw = raw.trim_end_matches(['\r', '\n']).to_owned();
            if pw.is_empty() {
                bail!(
                    "macOS guest SSH password file {} is empty",
                    pw_file.display()
                );
            }
            return Ok(Self {
                user,
                method: GuestSshMethod::Password(pw),
            });
        }

        if let Some(pw) = env.password.filter(|p| !p.is_empty()) {
            return Ok(Self {
                user,
                method: GuestSshMethod::Password(pw),
            });
        }

        let explicit_allow = env
            .allow_default_ssh
            .as_deref()
            .is_some_and(|v| v.eq_ignore_ascii_case("true") || v == "1");
        if stream_name(runner_image) == DEFAULT_MACOS_RUNNER_IMAGE || explicit_allow {
            return Ok(Self {
                user,
                method: GuestSshMethod::Password(LEGACY_IMAGE_SSH_PASSWORD.to_owned()),
            });
        }

        bail!(
            "macOS runner image '{runner_image}' requires explicit SSH credentials \
             ({ENV_MACOS_SSH_KEY_FILE} or {ENV_MACOS_SSH_PASSWORD_FILE}; set \
             {ENV_MACOS_ALLOW_DEFAULT_SSH}=true only if the custom image intentionally \
             uses the legacy image-contract login)"
        )
    }
}

/// Validates that the guest DHCP lease is a private RFC1918 IPv4 address on
/// local vmnet NAT, preventing accidental SSH connections to host loopback
/// (`127.0.0.0/8`) or off-host public endpoints.
fn validate_guest_ip(ip: &str) -> Result<Ipv4Addr> {
    let addr: Ipv4Addr = ip
        .parse()
        .with_context(|| format!("guest reported non-IPv4 address {ip:?}"))?;
    if !addr.is_private() {
        bail!("refusing to dial non-private guest SSH address {addr}");
    }
    Ok(addr)
}

/// Validates that `encoded_jit_config` is a non-empty base64 token safe to pass
/// to `run.sh --jitconfig`.
fn validate_jit_config(encoded: &str) -> Result<()> {
    let valid = !encoded.is_empty()
        && encoded
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'_' | b'-'));
    if !valid {
        bail!("encoded JIT config is empty or contains non-base64 characters");
    }
    Ok(())
}

/// Retry SSH connect+auth until the guest's sshd answers or the deadline
/// passes. A booting guest refuses connections long after it has an
/// address, so failures here are the wait, not errors.
async fn connect_ssh(
    ip: Ipv4Addr,
    auth_cfg: &GuestSshAuth,
    deadline: tokio::time::Instant,
) -> Result<SshHandle<SshClient>> {
    let config = Arc::new(SshConfig {
        // Long-idle sessions are normal (a quiet job step); keepalives
        // detect a wedged guest instead of an inactivity timeout killing
        // healthy sessions.
        keepalive_interval: Some(Duration::from_secs(15)),
        ..SshConfig::default()
    });
    let key = match &auth_cfg.method {
        GuestSshMethod::KeyFile(path) => Some(Arc::new(
            russh::keys::load_secret_key(path, None)
                .with_context(|| format!("loading guest SSH key {}", path.display()))?,
        )),
        GuestSshMethod::Password(_) => None,
    };
    loop {
        match try_ssh(Arc::clone(&config), ip, auth_cfg, key.as_ref()).await {
            Ok(handle) => return Ok(handle),
            Err(e) => {
                if tokio::time::Instant::now() >= deadline {
                    return Err(e).context(format!(
                        "guest sshd did not answer within {}s",
                        GUEST_READY_BUDGET.as_secs()
                    ));
                }
                debug!(%ip, error = %e, "guest ssh not ready; retrying");
                tokio::time::sleep(READY_POLL_INTERVAL).await;
            }
        }
    }
}

async fn try_ssh(
    config: Arc<SshConfig>,
    ip: Ipv4Addr,
    auth_cfg: &GuestSshAuth,
    loaded_key: Option<&Arc<russh::keys::PrivateKey>>,
) -> Result<SshHandle<SshClient>> {
    let mut handle = russh::client::connect(config, (ip, SSH_PORT), SshClient)
        .await
        .context("ssh connect")?;
    let auth = match (&auth_cfg.method, loaded_key) {
        (GuestSshMethod::KeyFile(_), Some(key)) => handle
            .authenticate_publickey(
                &auth_cfg.user,
                PrivateKeyWithHashAlg::new(Arc::clone(key), Some(HashAlg::Sha256)),
            )
            .await
            .context("ssh publickey auth")?,
        (GuestSshMethod::KeyFile(_), None) => unreachable!("key was preloaded before retry loop"),
        (GuestSshMethod::Password(password), _) => handle
            .authenticate_password(&auth_cfg.user, password)
            .await
            .context("ssh password auth")?,
    };
    if !auth.success() {
        bail!("guest rejected configured SSH credentials");
    }
    Ok(handle)
}

/// Accepts any host key: each guest is freshly cloned (its host keys are
/// meaningless), and the connection never leaves this host's vmnet NAT.
struct SshClient;

impl russh::client::Handler for SshClient {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        _server_public_key: &russh::keys::ssh_key::PublicKey,
    ) -> Result<bool, Self::Error> {
        Ok(true)
    }
}

/// A guest whose runner has been started. Held by the caller while the job
/// runs: [`wait`](Self::wait) observes the runner's exit, then
/// [`destroy`](Self::destroy) tears the guest down — awaited, so the
/// caller's bookkeeping settles only after the guest is actually gone. The
/// embedded [`VmGuard`] is a panic safety net, not the teardown path.
pub struct RunningVm {
    client: MacosServiceClient<SharedHttp2Connection>,
    guard: VmGuard,
    name: String,
    ssh: SshHandle<SshClient>,
    channel: russh::Channel<russh::client::Msg>,
    log: Option<JobLog>,
}

impl RunningVm {
    /// Block until the runner command exits and return its exit status, if
    /// the guest reported one before the session closed. No cleanup —
    /// follow with [`destroy`](Self::destroy). The agent reports no outcome
    /// upstream (the GitHub webhook is authoritative); the code is for
    /// logging.
    pub async fn wait(&mut self) -> Option<u32> {
        let mut code = None;
        while let Some(msg) = self.channel.wait().await {
            match msg {
                // The guest is destroyed when the job ends, so this session
                // is the only chance to keep its output. `Data` is the
                // runner's stdout, `ExtendedData` its stderr; both go to the
                // job's log in arrival order.
                ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. } => {
                    if let Some(log) = &self.log {
                        log.write(&data).await;
                    }
                }
                ChannelMsg::ExitStatus { exit_status } => code = Some(exit_status),
                _ => {}
            }
        }
        code
    }

    /// Destroy the guest, awaited — the completion, cancellation, and
    /// shutdown teardown alike (removing the VM kills the runner and every
    /// process in it). Once this returns the guest is gone, or its removal
    /// failed loudly in the log.
    pub async fn destroy(self) {
        let Self {
            client,
            guard,
            name,
            ssh,
            channel,
            log: _,
        } = self;
        guard.defuse();
        drop(channel);
        let _ = ssh.disconnect(Disconnect::ByApplication, "", "en").await;
        remove_vm(&client, &name).await;
    }
}

/// Force-remove a guest, awaited and idempotent: "not found" is the normal
/// no-leftover case, anything else is logged — the job itself already
/// concluded, so removal failures must not fail the caller.
async fn remove_vm(client: &MacosServiceClient<SharedHttp2Connection>, name: &str) {
    let request = RemoveMacosMachineRequest {
        name: name.to_owned(),
        force: true,
        ..Default::default()
    };
    match client.remove(request).await {
        Ok(_) => {}
        Err(status) if status.code == connectrpc::ErrorCode::NotFound => {}
        // The daemon maps not-found to Internal today; match on message
        // until it grows structured codes.
        Err(status)
            if status
                .message
                .as_deref()
                .unwrap_or_default()
                .contains("not found") => {}
        Err(status) => warn!(guest = name, error = %status, "failed to remove macOS guest"),
    }
}

/// Removes the guest on drop — the panic safety net. Every deliberate exit
/// ([`RunningVm::destroy`]) defuses the guard and awaits the teardown
/// itself; this drop path only fires when the runner task dies without
/// reaching one. The spawned cleanup is fire-and-forget by necessity (drop
/// cannot await); it must never be the path a correctness guarantee rides
/// on.
struct VmGuard {
    client: MacosServiceClient<SharedHttp2Connection>,
    name: String,
    defused: bool,
}

impl VmGuard {
    fn new(client: MacosServiceClient<SharedHttp2Connection>, name: String) -> Self {
        Self {
            client,
            name,
            defused: false,
        }
    }

    /// Disarm the guard after normal completion.
    fn defuse(mut self) {
        self.defused = true;
    }
}

impl Drop for VmGuard {
    fn drop(&mut self) {
        if self.defused {
            return;
        }
        let client = self.client.clone();
        let name = std::mem::take(&mut self.name);
        tokio::spawn(async move {
            remove_vm(&client, &name).await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn machine_names_are_deterministic_and_prefixed() {
        assert_eq!(machine_name("rjob_abc"), "runner-rjob_abc");
    }

    #[test]
    fn stream_name_strips_pinned_version() {
        assert_eq!(stream_name("tahoe-base"), "tahoe-base");
        assert_eq!(stream_name("tahoe-base@2026.07.03"), "tahoe-base");
    }

    /// Full provision→ssh→exec→destroy cycle against a live daemon.
    /// Requires `arcbox-daemon` running with the default image pulled
    /// (`abctl macos image pull tahoe-base`); run manually:
    /// `cargo test -p arcbox-runner-agent vm_round_trip -- --ignored`.
    #[tokio::test]
    #[ignore = "needs a live arcbox-daemon with the tahoe-base image installed"]
    async fn vm_round_trip_boots_and_execs_over_ssh() {
        let socket = arcbox_constants::paths::HostLayout::from_env_or_default().grpc_socket;
        let runner = VmRunner::new(&socket, "tahoe-base")
            .await
            .expect("daemon probe");
        let mut running = runner
            .start_with_command(
                &RunSpec {
                    job_id: "itest",
                    encoded_jit_config: "",
                    runner_image: "tahoe-base",
                    log: None,
                },
                "/usr/bin/true",
            )
            .await
            .expect("provision guest and exec");
        assert_eq!(running.wait().await, Some(0));
        running.destroy().await;
    }

    #[test]
    fn guest_size_floors_to_image_minimums() {
        let image = MacosImageSummary {
            minimum_cpu_count: 2,
            minimum_memory_mib: 4096,
            ..Default::default()
        };
        // Big host: all cores, half the memory.
        assert_eq!(guest_size(&image, 12, 49152), (12, 24576));
        // Tiny host: the image minimums win.
        assert_eq!(guest_size(&image, 1, 4096), (2, 4096));
    }

    #[test]
    fn ssh_auth_gates_default_fallback_and_prefers_explicit_credentials() {
        // Custom images refuse the hardcoded fallback unless explicitly configured.
        assert!(GuestSshAuth::resolve("custom-macos@1.0", SshEnvOverrides::default()).is_err());
        assert_eq!(
            GuestSshAuth::resolve(
                "custom-macos@1.0",
                SshEnvOverrides {
                    allow_default_ssh: Some("true".to_owned()),
                    ..SshEnvOverrides::default()
                },
            )
            .unwrap(),
            GuestSshAuth {
                user: "admin".to_owned(),
                method: GuestSshMethod::Password("admin".to_owned()),
            }
        );

        // Built-in tahoe-base stream retains compatibility when unconfigured.
        assert_eq!(
            GuestSshAuth::resolve("tahoe-base@2026.07.03", SshEnvOverrides::default()).unwrap(),
            GuestSshAuth {
                user: "admin".to_owned(),
                method: GuestSshMethod::Password("admin".to_owned()),
            }
        );

        // Explicit key file overrides password fallback on any image.
        let key_path = PathBuf::from("/tmp/runner_id_ed25519");
        assert_eq!(
            GuestSshAuth::resolve(
                "custom-macos",
                SshEnvOverrides {
                    user: Some("ci".to_owned()),
                    key_file: Some(key_path.clone()),
                    ..SshEnvOverrides::default()
                },
            )
            .unwrap(),
            GuestSshAuth {
                user: "ci".to_owned(),
                method: GuestSshMethod::KeyFile(key_path),
            }
        );

        // Password file trims trailing newline and rejects empty files.
        let dir = tempfile::tempdir().unwrap();
        let pw_path = dir.path().join("ssh_pass");
        std::fs::write(&pw_path, "s3cr3t\n").unwrap();
        assert_eq!(
            GuestSshAuth::resolve(
                "custom-macos",
                SshEnvOverrides {
                    password_file: Some(pw_path),
                    ..SshEnvOverrides::default()
                },
            )
            .unwrap(),
            GuestSshAuth {
                user: "admin".to_owned(),
                method: GuestSshMethod::Password("s3cr3t".to_owned()),
            }
        );
    }

    #[test]
    fn guest_ip_and_jit_config_validators_reject_unsafe_inputs() {
        assert_eq!(
            validate_guest_ip("192.168.64.5").unwrap(),
            Ipv4Addr::new(192, 168, 64, 5)
        );
        for bad_ip in [
            "127.0.0.1",
            "0.0.0.0",
            "169.254.1.10",
            "8.8.8.8",
            "localhost",
        ] {
            assert!(
                validate_guest_ip(bad_ip).is_err(),
                "accepted unsafe guest IP {bad_ip:?}"
            );
        }

        validate_jit_config("dGVzdC1qaXQtY29uZmln_012+/==").unwrap();
        for bad_jit in ["", "bad'quote", "bad space", "bad\nline", "$(whoami)"] {
            assert!(
                validate_jit_config(bad_jit).is_err(),
                "accepted unsafe JIT config {bad_jit:?}"
            );
        }
    }
}
